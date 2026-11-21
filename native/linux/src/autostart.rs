use rustix::{
    fd::{AsRawFd, OwnedFd},
    fs::{self, Access, AtFlags, Mode, OFlags},
    io::Errno,
};
use std::{
    env,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

const DESKTOP_FILE: &str = "computer-use.desktop";
const SYSTEM_CONFIG: &str = "/etc/xdg";
const PACKAGED_ENTRY: &[u8] = include_bytes!("../../../packaging/assets/computer-use.desktop");
const DISABLED_ENTRY: &[u8] = b"[Desktop Entry]\nHidden=true\n";
const DIR_FLAGS: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(crate) struct Autostart {
    user: Option<PathBuf>,
    system: Vec<PathBuf>,
}

enum Entry {
    Missing,
    Matching { _file: File, stat: fs::Stat },
    Custom,
}

enum UserDir {
    Present(OwnedFd),
    Missing { parent: OwnedFd },
}

impl Autostart {
    pub(crate) fn from_env() -> Self {
        Self::new(
            env::var_os("XDG_CONFIG_HOME").as_deref(),
            env::var_os("HOME").as_deref(),
            env::var_os("XDG_CONFIG_DIRS").as_deref(),
        )
    }

    fn new(config_home: Option<&OsStr>, home: Option<&OsStr>, dirs: Option<&OsStr>) -> Self {
        let system: Vec<_> = env::split_paths(
            dirs.filter(|value| !value.is_empty())
                .unwrap_or(OsStr::new(SYSTEM_CONFIG)),
        )
        .filter(|path| path.is_absolute())
        .map(|path| path.join("autostart"))
        .collect();
        let user = config_home
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                home.map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join(".config"))
            })
            .map(|path| path.join("autostart"))
            .filter(|path| path != Path::new("/etc/xdg/autostart") && !system.contains(path));
        Self { user, system }
    }

    pub(crate) fn checked(&self) -> Option<bool> {
        match self.checked_inner() {
            Ok(checked) => checked,
            Err(error) => {
                eprintln!("computer-use: could not read XDG autostart settings: {error}");
                None
            }
        }
    }

    fn checked_inner(&self) -> io::Result<Option<bool>> {
        let Some(user) = self.user.as_deref() else {
            return Ok(None);
        };
        if !self.has_packaged_entry()? {
            return Ok(None);
        }
        let dir = open_user_dir(user, false)?;
        let existing = match &dir {
            UserDir::Present(dir) | UserDir::Missing { parent: dir } => dir,
        };
        fs::accessat(
            existing,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
        Ok(match dir {
            UserDir::Present(dir) => match user_entry(&dir)? {
                Entry::Missing => Some(true),
                Entry::Matching { .. } => Some(false),
                Entry::Custom => None,
            },
            UserDir::Missing { .. } => Some(true),
        })
    }

    pub(crate) fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        let user = self.user.as_deref().ok_or_else(unavailable)?;
        if !self.has_packaged_entry()? {
            return Err(unavailable());
        }
        let dir = match open_user_dir(user, !enabled)? {
            UserDir::Present(dir) => dir,
            UserDir::Missing { .. } if enabled => return Ok(()),
            UserDir::Missing { .. } => return Err(unavailable()),
        };
        match (user_entry(&dir)?, enabled) {
            (Entry::Missing, false) => {
                // Keep the temporary file and atomic publication in the pinned directory.
                let mut temp =
                    tempfile::NamedTempFile::new_in(format!("/proc/self/fd/{}", dir.as_raw_fd()))?;
                temp.write_all(DISABLED_ENTRY)?;
                fs::linkat(fs::CWD, temp.path(), &dir, DESKTOP_FILE, AtFlags::empty())?;
                Ok(())
            }
            (Entry::Matching { _file, stat }, true) => {
                let current = fs::statat(&dir, DESKTOP_FILE, AtFlags::SYMLINK_NOFOLLOW)?;
                if current.st_dev != stat.st_dev
                    || current.st_ino != stat.st_ino
                    || current.st_ctime != stat.st_ctime
                    || current.st_ctime_nsec != stat.st_ctime_nsec
                {
                    return Err(unavailable());
                }
                Ok(fs::unlinkat(&dir, DESKTOP_FILE, AtFlags::empty())?)
            }
            (Entry::Matching { .. }, false) | (Entry::Missing, true) => Ok(()),
            (Entry::Custom, _) => Err(unavailable()),
        }
    }

    fn has_packaged_entry(&self) -> io::Result<bool> {
        for path in &self.system {
            match read_entry(fs::CWD, &path.join(DESKTOP_FILE), PACKAGED_ENTRY, false)? {
                Entry::Missing => continue,
                Entry::Matching { .. } => return Ok(true),
                Entry::Custom => return Ok(false),
            }
        }
        Ok(false)
    }
}

fn unavailable() -> io::Error {
    io::Error::other("the XDG autostart entry is missing or customized")
}

fn open_user_dir(path: &Path, create: bool) -> rustix::io::Result<UserDir> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(Errno::INVAL);
    }
    let mut dir = fs::open("/", DIR_FLAGS, Mode::empty())?;
    for component in path.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => name,
            _ => return Err(Errno::INVAL),
        };
        dir = match fs::openat(&dir, name, DIR_FLAGS, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match fs::mkdirat(&dir, name, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error),
                }
                fs::openat(&dir, name, DIR_FLAGS, Mode::empty())?
            }
            Err(Errno::NOENT) => return Ok(UserDir::Missing { parent: dir }),
            opened => opened?,
        };
    }
    Ok(UserDir::Present(dir))
}

fn user_entry(dir: &OwnedFd) -> io::Result<Entry> {
    read_entry(dir, Path::new(DESKTOP_FILE), DISABLED_ENTRY, true)
}

fn read_entry(
    dir: impl rustix::fd::AsFd,
    path: &Path,
    expected: &[u8],
    user: bool,
) -> io::Result<Entry> {
    let file = match fs::openat(
        dir,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT) => return Ok(Entry::Missing),
        Err(Errno::LOOP) => return Ok(Entry::Custom),
        Err(error) => return Err(error.into()),
    };
    let stat = fs::fstat(&file)?;
    if !fs::FileType::from_raw_mode(stat.st_mode).is_file()
        || (user && (stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_nlink != 1))
    {
        return Ok(Entry::Custom);
    }
    let mut contents = Vec::new();
    (&file)
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut contents)?;
    if contents == expected || (user && Some(contents.as_slice()) == expected.strip_suffix(b"\n")) {
        Ok(Entry::Matching { _file: file, stat })
    } else {
        Ok(Entry::Custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    fn setup(root: &Path) -> Autostart {
        let system = root.join("system").join("autostart");
        fs::create_dir_all(&system).unwrap();
        fs::write(system.join(DESKTOP_FILE), PACKAGED_ENTRY).unwrap();
        Autostart::new(
            Some(root.join("user").as_os_str()),
            None,
            Some(system.parent().unwrap().as_os_str()),
        )
    }

    #[test]
    fn resolves_config_locations_without_using_relative_paths() {
        let home = Some(OsStr::new("/home/user"));
        for config in [None, Some(OsStr::new("")), Some(OsStr::new("relative"))] {
            let autostart = Autostart::new(config, home, None);
            assert_eq!(
                autostart.user.unwrap(),
                Path::new("/home/user/.config/autostart")
            );
            assert_eq!(autostart.system, [Path::new("/etc/xdg/autostart")]);
        }
        let autostart = Autostart::new(
            Some(OsStr::new("/custom")),
            home,
            Some(OsStr::new("/priority:relative::/lower")),
        );
        assert_eq!(autostart.user.unwrap(), Path::new("/custom/autostart"));
        assert_eq!(
            autostart.system,
            [
                Path::new("/priority/autostart"),
                Path::new("/lower/autostart")
            ]
        );
        assert!(
            Autostart::new(None, Some(OsStr::new("relative")), None)
                .user
                .is_none()
        );
        assert!(
            Autostart::new(Some(OsStr::new("/etc/xdg")), home, None)
                .user
                .is_none()
        );
    }

    #[test]
    fn defaults_to_packaged_entry_and_toggles_the_user_override() {
        let root = tempfile::tempdir().unwrap();
        let autostart = setup(root.path());
        let entry = autostart.user.as_ref().unwrap().join(DESKTOP_FILE);
        assert_eq!(autostart.checked(), Some(true));
        autostart.set_enabled(false).unwrap();
        assert_eq!(fs::read(&entry).unwrap(), DISABLED_ENTRY);
        assert_eq!(autostart.checked(), Some(false));
        autostart.set_enabled(true).unwrap();
        assert!(!entry.exists());
        assert_eq!(autostart.checked(), Some(true));
        assert_eq!(
            fs::read(autostart.system[0].join(DESKTOP_FILE)).unwrap(),
            PACKAGED_ENTRY
        );
    }

    #[test]
    fn recognizes_the_documented_minimal_override_without_a_final_newline() {
        let root = tempfile::tempdir().unwrap();
        let autostart = setup(root.path());
        let user = autostart.user.as_ref().unwrap();
        fs::create_dir_all(user).unwrap();
        let entry = user.join(DESKTOP_FILE);
        fs::write(&entry, b"[Desktop Entry]\nHidden=true").unwrap();
        assert_eq!(autostart.checked(), Some(false));
        autostart.set_enabled(true).unwrap();
        assert!(!entry.exists());
    }

    #[test]
    fn unavailable_if_system_entry_is_absent_or_shadowed() {
        let root = tempfile::tempdir().unwrap();
        let mut autostart = setup(root.path());
        let system_entry = autostart.system[0].join(DESKTOP_FILE);
        fs::remove_file(&system_entry).unwrap();
        assert_eq!(autostart.checked(), None);
        assert!(autostart.set_enabled(false).is_err());
        assert!(!autostart.user.as_ref().unwrap().exists());

        fs::write(&system_entry, PACKAGED_ENTRY).unwrap();
        let preferred = root.path().join("higher");
        fs::create_dir(&preferred).unwrap();
        fs::write(preferred.join(DESKTOP_FILE), DISABLED_ENTRY).unwrap();
        autostart.system.insert(0, preferred);
        assert_eq!(autostart.checked(), None);
    }

    #[test]
    fn unavailable_without_write_and_search_access_to_the_user_directory() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let autostart = setup(root.path());
        let user = autostart.user.as_ref().unwrap();
        let config = user.parent().unwrap();
        fs::create_dir(config).unwrap();
        for (path, mode) in [(config, 0o500), (config, 0o600)] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            let checked = autostart.checked();
            let disabled = autostart.set_enabled(false);
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(checked, None);
            assert!(disabled.is_err());
            assert!(!user.exists());
        }

        fs::create_dir(user).unwrap();
        fs::set_permissions(user, fs::Permissions::from_mode(0o500)).unwrap();
        let checked = autostart.checked();
        let disabled = autostart.set_enabled(false);
        fs::set_permissions(user, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(checked, None);
        assert!(disabled.is_err());
        assert!(!user.join(DESKTOP_FILE).exists());
    }

    #[test]
    fn never_changes_custom_overrides_or_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let autostart = setup(root.path());
        let user = autostart.user.as_ref().unwrap();
        fs::create_dir_all(user).unwrap();
        let entry = user.join(DESKTOP_FILE);
        let custom = b"[Desktop Entry]\nHidden=true\nX-Custom=value\n";
        fs::write(&entry, custom).unwrap();
        assert_eq!(autostart.checked(), None);
        assert!(autostart.set_enabled(true).is_err());
        assert!(autostart.set_enabled(false).is_err());
        assert_eq!(fs::read(&entry).unwrap(), custom);

        fs::remove_file(&entry).unwrap();
        let target = root.path().join("unrelated.desktop");
        fs::write(&target, DISABLED_ENTRY).unwrap();
        symlink(&target, &entry).unwrap();
        assert_eq!(autostart.checked(), None);
        assert!(autostart.set_enabled(true).is_err());
        assert!(autostart.set_enabled(false).is_err());
        assert_eq!(fs::read_link(&entry).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), DISABLED_ENTRY);

        fs::remove_file(&entry).unwrap();
        fs::remove_dir(user).unwrap();
        let target_dir = root.path().join("unrelated");
        fs::create_dir(&target_dir).unwrap();
        symlink(&target_dir, user).unwrap();
        assert_eq!(autostart.checked(), None);
        assert!(autostart.set_enabled(false).is_err());
        assert!(!target_dir.join(DESKTOP_FILE).exists());
    }
}
