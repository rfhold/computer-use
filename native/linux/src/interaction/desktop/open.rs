use std::{
    env, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use computer_use_protocol::v1::os_open_request;
use rustix::fs::{Access, access};
use tokio::{fs, process::Command, time::timeout};
use tonic::Status;
use url::Url;

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const GIO: &str = "gio";
const GTK_LAUNCH: &str = "gtk-launch";

#[derive(Debug)]
pub(super) enum Target {
    Url(Url),
    Path(PathBuf),
    App(String),
}

impl Target {
    pub fn validate(target: Option<os_open_request::Target>) -> Result<Self, Status> {
        fn valid(value: &str) -> bool {
            (1..=8192).contains(&value.len()) && !value.chars().any(char::is_control)
        }

        match target {
            Some(os_open_request::Target::Url(value)) => {
                let invalid = || {
                    Status::invalid_argument(
                        "Expected an HTTP(S) URL with a host and no credentials",
                    )
                };
                let (scheme, after_scheme) = value.split_once("://").ok_or_else(invalid)?;
                let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
                if !valid(&value)
                    || !(scheme.eq_ignore_ascii_case("http")
                        || scheme.eq_ignore_ascii_case("https"))
                    || authority.is_empty()
                    || authority.contains('@')
                    || value.chars().any(|c| c.is_whitespace() || c == '\\')
                    || value
                        .as_bytes()
                        .iter()
                        .enumerate()
                        .filter(|&(_, byte)| *byte == b'%')
                        .any(|(i, _)| {
                            !value
                                .as_bytes()
                                .get(i + 1..i + 3)
                                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
                        })
                {
                    return Err(invalid());
                }
                let url = Url::parse(&value).map_err(|_| invalid())?;
                if !url.has_host() || !url.username().is_empty() || url.password().is_some() {
                    return Err(invalid());
                }
                Ok(Self::Url(url))
            }
            Some(os_open_request::Target::Path(value)) => {
                let path = PathBuf::from(&value);
                if !valid(&value) || !path.is_absolute() {
                    return Err(Status::invalid_argument(
                        "Expected an absolute file or folder path",
                    ));
                }
                Ok(Self::Path(path))
            }
            Some(os_open_request::Target::BundleId(id)) => {
                let stem = id.strip_suffix(".desktop").unwrap_or(&id);
                if stem.len() > 255 - ".desktop".len()
                    || !stem.starts_with(|c: char| c.is_ascii_alphanumeric())
                    || !stem
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                {
                    return Err(Status::invalid_argument(
                        "Expected an installed Linux desktop application ID",
                    ));
                }
                // gtk-launch resolves a desktop ID through GIO's installed application
                // database, unlike `gio launch`, which takes a desktop file path.
                Ok(Self::App(format!("{stem}.desktop")))
            }
            None => Err(Status::invalid_argument(
                "Expected a URL, path, or application ID",
            )),
        }
    }
}

pub(super) fn available() -> bool {
    // The contract has one capability for all three open modes.
    helper(GIO).is_some() && helper(GTK_LAUNCH).is_some()
}

pub(super) async fn dispatch(target: Target) -> Result<(), Status> {
    timeout(OPEN_TIMEOUT, async {
        let (program, argument) = match target {
            Target::Url(url) => (GIO, url.into()),
            Target::Path(path) => (GIO, file_url(&path).await?),
            Target::App(id) => (GTK_LAUNCH, id),
        };
        let path = helper(program).ok_or_else(|| {
            Status::failed_precondition(format!(
                "Required executable {program} was not found in the backend's PATH"
            ))
        })?;
        run(command(&path, program, &argument)).await
    })
    .await
    .map_err(|_| Status::deadline_exceeded("Desktop open request did not finish in time"))?
}

fn command(path: &Path, program: &str, argument: &str) -> Command {
    let mut command = Command::new(path);
    if program == GIO {
        command.arg("open");
    }
    command.arg("--").arg(argument);
    command
}

async fn run(mut command: Command) -> Result<(), Status> {
    let failure = || Status::failed_precondition("The desktop could not open the requested target");
    let exit = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|_| failure())?;
    if exit.success() {
        Ok(())
    } else {
        Err(failure())
    }
}

fn helper(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|file| file.is_file() && access(file, Access::EXEC_OK).is_ok())
}

async fn file_url(path: &Path) -> Result<String, Status> {
    let lookup_error = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => Status::not_found("File or folder not found"),
        io::ErrorKind::PermissionDenied => {
            Status::permission_denied("Cannot access file or folder")
        }
        _ => Status::failed_precondition("Could not access file or folder"),
    };
    let path = fs::canonicalize(path).await.map_err(lookup_error)?;
    let info = fs::metadata(&path).await.map_err(lookup_error)?;
    if !(info.is_file() || info.is_dir()) {
        return Err(Status::invalid_argument(
            "Expected a regular file or folder",
        ));
    }
    if info.is_file()
        && (info.permissions().mode() & 0o111 != 0
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop")))
    {
        return Err(Status::invalid_argument(
            "Cannot open executable files or desktop launchers as paths",
        ));
    }
    Url::from_file_path(path)
        .map(String::from)
        .map_err(|_| Status::invalid_argument("Expected an absolute file or folder path"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use computer_use_protocol::v1::os_open_request::Target::{BundleId, Path as File, Url as Web};
    use tonic::Code;

    #[test]
    fn rejects_unapproved_url_id_and_path_forms_without_echoing_them() {
        let cases = [
            Web("file:///tmp/secret".into()),
            Web("javascript:secret".into()),
            Web("https:/secret".into()),
            Web("https:///secret".into()),
            Web("https://secret@example.com/".into()),
            Web("https://@example.com/secret".into()),
            Web("https://example.com:bad/secret".into()),
            Web("https://exa mple.com/secret".into()),
            Web("https://example.com\\secret".into()),
            Web("https://example.com/%oops/secret".into()),
            Web(format!("https://example.com/{}", "x".repeat(8192))),
            File("../secret".into()),
            File("/tmp/secret\n".into()),
            BundleId("/tmp/secret.desktop".into()),
            BundleId("secret/app".into()),
            BundleId("--secret".into()),
            BundleId("secret --flag".into()),
            BundleId(".desktop".into()),
            BundleId("s".repeat(256)),
        ];
        for target in cases {
            let error = Target::validate(Some(target)).unwrap_err();
            assert_eq!(error.code(), Code::InvalidArgument);
            assert!(!error.message().contains("secret"));
        }
        assert_eq!(
            Target::validate(None).unwrap_err().code(),
            Code::InvalidArgument
        );
    }

    #[test]
    fn only_passes_one_target_and_no_launch_arguments() {
        let Target::App(id) = Target::validate(Some(BundleId("com.example.Test".into()))).unwrap()
        else {
            panic!("expected an application ID");
        };
        assert_eq!(id, "com.example.Test.desktop");
        let Target::Url(url) =
            Target::validate(Some(Web("HTTPS://example.com/a%20b?q=@&x=%25".into()))).unwrap()
        else {
            panic!("expected a URL");
        };
        let gio = command(Path::new("/example/gio"), GIO, url.as_str());
        let gtk = command(Path::new("/example/gtk-launch"), GTK_LAUNCH, &id);
        assert_eq!(
            gio.as_std().get_args().collect::<Vec<_>>(),
            ["open", "--", "https://example.com/a%20b?q=@&x=%25"]
        );
        assert_eq!(
            gtk.as_std().get_args().collect::<Vec<_>>(),
            ["--", "com.example.Test.desktop"]
        );
    }

    #[tokio::test]
    async fn only_existing_non_executable_file_or_directory_maps_to_a_file_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file #?.txt");
        assert_eq!(file_url(&path).await.unwrap_err().code(), Code::NotFound);
        fs::write(&path, b"test").await.unwrap();
        assert!(
            file_url(&path)
                .await
                .unwrap()
                .ends_with("file%20%23%3F.txt")
        );
        assert!(file_url(dir.path()).await.unwrap().starts_with("file:///"));
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o744))
            .await
            .unwrap();
        let alias = dir.path().join("alias");
        fs::symlink(&path, &alias).await.unwrap();
        assert_eq!(
            file_url(&alias).await.unwrap_err().code(),
            Code::InvalidArgument
        );
        let desktop = dir.path().join("app.desktop");
        fs::write(&desktop, b"test").await.unwrap();
        assert_eq!(
            file_url(&desktop).await.unwrap_err().code(),
            Code::InvalidArgument
        );
        let special = dir.path().join("special");
        let _socket = std::os::unix::net::UnixListener::bind(&special).unwrap();
        assert_eq!(
            file_url(&special).await.unwrap_err().code(),
            Code::InvalidArgument
        );
    }

    #[tokio::test]
    async fn opener_success_and_failure_reflect_helper_exit_without_exposing_output() {
        let mut ok = Command::new("/bin/sh");
        ok.args(["-c", "exit 0"]);
        run(ok).await.unwrap();

        let mut failure = Command::new("/bin/sh");
        failure.args(["-c", "echo secret >&2; exit 1"]);
        let error = run(failure).await.unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition);
        assert!(!error.message().contains("secret"));
    }
}
