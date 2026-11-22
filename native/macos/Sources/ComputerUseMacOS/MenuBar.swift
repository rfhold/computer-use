import AppKit
import CoreGraphics
import ServiceManagement

@MainActor
final class MenuBar: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private let login = SMAppService.mainApp
    private let loginItem = NSMenuItem(title: "Launch at Login", action: #selector(toggleLogin), keyEquivalent: "")
    private let settingsItem = NSMenuItem(title: "Open Login Items Settings…", action: #selector(openLoginSettings), keyEquivalent: "")
    private let inputItem = NSMenuItem(title: "Enable Desktop Input…", action: #selector(enableDesktopInput), keyEquivalent: "")
    private var statusItem: NSStatusItem?
    private var shutdown: (() -> Void)?
    private var terminationPending = false

    func install(shutdown: @escaping () -> Void) {
        self.shutdown = shutdown
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        item.button?.image = Self.icon()
        item.button?.toolTip = "Computer Use"
        item.button?.setAccessibilityLabel("Computer Use")

        let menu = NSMenu()
        menu.delegate = self
        loginItem.target = self
        menu.addItem(loginItem)
        settingsItem.target = self
        menu.addItem(settingsItem)
        inputItem.target = self
        menu.addItem(inputItem)
        menu.addItem(.separator())
        let quit = NSMenuItem(title: "Quit Computer Use", action: #selector(quitApp), keyEquivalent: "q")
        quit.target = self
        menu.addItem(quit)
        item.menu = menu
        statusItem = item

        let firstLaunchKey = "DidAttemptLoginRegistration"
        if !UserDefaults.standard.bool(forKey: firstLaunchKey) {
            UserDefaults.standard.set(true, forKey: firstLaunchKey)
            if login.status == .notRegistered {
                do {
                    try login.register()
                } catch {
                    NSLog("Computer Use could not enable Launch at Login: %@", error.localizedDescription)
                }
            }
        }
    }

    func menuWillOpen(_ menu: NSMenu) {
        let status = login.status
        settingsItem.isHidden = status != .requiresApproval
        inputItem.isHidden = CGPreflightPostEventAccess()
        switch status {
        case .enabled: loginItem.state = .on
        case .requiresApproval: loginItem.state = .mixed
        default: loginItem.state = .off
        }
    }

    @objc private func toggleLogin() {
        do {
            switch login.status {
            case .enabled, .requiresApproval:
                try login.unregister()
            default:
                try login.register()
                if login.status == .requiresApproval {
                    SMAppService.openSystemSettingsLoginItems()
                }
            }
        } catch {
            let alert = NSAlert(error: error)
            alert.messageText = "Could not change Launch at Login"
            alert.runModal()
        }
    }

    @objc private func openLoginSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }

    @objc private func enableDesktopInput() {
        _ = CGRequestPostEventAccess()
    }

    @objc private func quitApp() {
        NSApplication.shared.terminate(nil)
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let shutdown else { return .terminateNow }
        terminationPending = true
        shutdown()
        return .terminateLater
    }

    func finishTermination() {
        if terminationPending {
            NSApplication.shared.reply(toApplicationShouldTerminate: true)
        }
    }

    private static func icon() -> NSImage {
        let image = NSImage(size: NSSize(width: 20, height: 18), flipped: false) { _ in
            NSColor.black.setFill()
            NSBezierPath(ovalIn: NSRect(x: 4, y: 8, width: 7, height: 7)).fill()
            NSBezierPath(roundedRect: NSRect(x: 1, y: 2, width: 13, height: 5),
                         xRadius: 2.5, yRadius: 2.5).fill()

            let robot = NSBezierPath(roundedRect: NSRect(x: 12, y: 8, width: 7, height: 6),
                                     xRadius: 1.5, yRadius: 1.5)
            for x in [13.2, 16.4] {
                robot.appendOval(in: NSRect(x: x, y: 10, width: 1.4, height: 1.4))
            }
            robot.windingRule = .evenOdd
            robot.fill()
            NSBezierPath(rect: NSRect(x: 15, y: 14, width: 1, height: 2)).fill()
            NSBezierPath(ovalIn: NSRect(x: 14.5, y: 15.5, width: 2, height: 2)).fill()
            return true
        }
        image.isTemplate = true
        return image
    }
}
