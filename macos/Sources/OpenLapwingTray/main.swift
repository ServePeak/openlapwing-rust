import AppKit
import Foundation
import LapwingClient
import ServiceManagement

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private var statusItem: NSStatusItem!
    private var menu: NSMenu!
    private var statusLine: NSMenuItem!
    private var copyItem: NSMenuItem!
    private var dashboardItem: NSMenuItem!
    private var reloadItem: NSMenuItem!
    private var loginItem: NSMenuItem!
    private var languageMenu: NSMenu!
    private var languageRootItem: NSMenuItem!

    private var l10n: L10n?
    private var daemonProcess: Process?
    private var uiProcess: Process?
    private var uiExecutablePath: String?
    private var isShuttingDown = false
    private let control = ControlClient()
    private var running = false
    private var currentPort: UInt16 = LapwingPaths.port()
    private var openedDashboardOnLaunch = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        NSWorkspace.shared.notificationCenter.addObserver(
            self,
            selector: #selector(handleAppTerminated(_:)),
            name: NSWorkspace.didTerminateApplicationNotification,
            object: nil
        )
        loadL10n()
        buildStatusItem()
        buildMenu()
        ensureDaemonAndRefresh()
    }

    func applicationWillTerminate(_ notification: Notification) {
        shutdownAll()
    }

    private func terminateUI() {
        if let ui = uiProcess {
            ui.terminationHandler = nil
            if ui.isRunning {
                ui.terminate()
            }
            uiProcess = nil
        }
        if let targetPath = uiExecutablePath {
            for app in NSWorkspace.shared.runningApplications where app.executableURL?.standardizedFileURL.path == targetPath {
                app.terminate()
            }
        }
    }

    private func shutdownAll() {
        guard !isShuttingDown else { return }
        isShuttingDown = true
        NSWorkspace.shared.notificationCenter.removeObserver(self)
        terminateUI()
        // Give the daemon no more work; it shuts down gracefully.
        _ = try? control.send(.shutdown)
    }

    @objc private func handleAppTerminated(_ notification: Notification) {
        guard !isShuttingDown,
              let targetPath = uiExecutablePath,
              let app = notification.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
              app.executableURL?.standardizedFileURL.path == targetPath
        else { return }
        shutdownAndTerminateTray()
    }

    private func shutdownAndTerminateTray() {
        guard !isShuttingDown else { return }
        isShuttingDown = true
        NSWorkspace.shared.notificationCenter.removeObserver(self)
        terminateUI()
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            _ = try? self?.control.send(.shutdown)
            DispatchQueue.main.async {
                NSApp.terminate(nil)
            }
        }
    }

    // MARK: - Status item + menu

    private func buildStatusItem() {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        if let button = statusItem.button {
            // Prefer the app's own menu-bar mark (template PNG bundled at
            // Contents/Resources/tray_icon.png); fall back to an SF Symbol.
            if let icon = Self.loadTrayIcon() {
                icon.isTemplate = true
                icon.size = NSSize(width: 18, height: 18)
                button.image = icon
            } else if let image = NSImage(systemSymbolName: "bird", accessibilityDescription: "OpenLapwing") {
                image.isTemplate = true
                button.image = image
            } else {
                button.title = "L"
            }
            button.toolTip = t("tooltip", fallback: "OpenLapwing")
        }
        menu = NSMenu()
        menu.delegate = self
        statusItem.menu = menu
    }

    /// Load the bundled menu-bar template icon, if present.
    private static func loadTrayIcon() -> NSImage? {
        let candidates: [URL] = [
            Bundle.main.resourceURL?.appendingPathComponent("tray_icon.png"),
            Bundle.main.bundleURL.appendingPathComponent("Contents/Resources/tray_icon.png"),
        ].compactMap { $0 }
        for url in candidates where FileManager.default.fileExists(atPath: url.path) {
            if let image = NSImage(contentsOf: url) {
                return image
            }
        }
        return nil
    }

    private func buildMenu() {
        menu.removeAllItems()

        statusLine = NSMenuItem(title: t("status_starting", fallback: "Status: Starting…"), action: nil, keyEquivalent: "")
        statusLine.isEnabled = false
        menu.addItem(statusLine)
        menu.addItem(.separator())

        copyItem = NSMenuItem(
            title: t("copy_address", fallback: "Copy Gateway URL"),
            action: #selector(copyAddress(_:)),
            keyEquivalent: ""
        )
        copyItem.target = self
        menu.addItem(copyItem)

        dashboardItem = NSMenuItem(
            title: t("open_dashboard", fallback: "Open Dashboard"),
            action: #selector(openDashboard(_:)),
            keyEquivalent: ""
        )
        dashboardItem.target = self
        menu.addItem(dashboardItem)

        reloadItem = NSMenuItem(
            title: t("reload_gateway", fallback: "Reload Gateway"),
            action: #selector(reloadGateway(_:)),
            keyEquivalent: ""
        )
        reloadItem.target = self
        menu.addItem(reloadItem)

        menu.addItem(.separator())

        languageRootItem = NSMenuItem(title: t("language", fallback: "Language"), action: nil, keyEquivalent: "")
        languageMenu = NSMenu()
        for code in L10n.supportedLocales {
            let item = NSMenuItem(title: Self.languageTitle(code), action: #selector(selectLanguage(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = code
            item.state = (l10n?.locale == code) ? .on : .off
            languageMenu.addItem(item)
        }
        languageRootItem.submenu = languageMenu
        menu.addItem(languageRootItem)

        loginItem = NSMenuItem(
            title: t("launch_at_login", fallback: "Launch at Login"),
            action: #selector(toggleLaunchAtLogin(_:)),
            keyEquivalent: ""
        )
        loginItem.target = self
        refreshLoginItem()
        menu.addItem(loginItem)

        menu.addItem(.separator())

        let quitItem = NSMenuItem(
            title: t("quit", fallback: "Quit OpenLapwing"),
            action: #selector(quitApp(_:)),
            keyEquivalent: "q"
        )
        quitItem.target = self
        menu.addItem(quitItem)

        updateMenuState()
    }

    private func updateMenuState() {
        if running {
            statusLine.title = format("status_running", fallback: "Status: Running (:%@)", String(currentPort))
            copyItem.title = format("copy_address", fallback: "Copy Gateway URL (%@)", "http://127.0.0.1:\(currentPort)")
            statusItem.button?.toolTip = format("tooltip", fallback: "OpenLapwing is running (%@)", "http://127.0.0.1:\(currentPort)")
        } else {
            statusLine.title = t("status_stopped", fallback: "Status: Not running")
            copyItem.title = t("copy_address", fallback: "Copy Gateway URL")
            statusItem.button?.toolTip = t("tooltip", fallback: "OpenLapwing")
        }
        copyItem.isEnabled = running
        reloadItem.isEnabled = running
        dashboardItem.isEnabled = true
    }

    // MARK: - NSMenuDelegate lazy refresh

    func menuWillOpen(_ menu: NSMenu) {
        statusLine.title = t("status_refreshing", fallback: "Status: Refreshing…")
        refreshStatusOnly()
    }

    private func ensureDaemonAndRefresh() {
        DispatchQueue.global(qos: .utility).async { [weak self] in
            guard let self else { return }
            if (try? self.control.send(.ping)) != nil {
                self.refreshStatus()
                self.openDashboardOnLaunchIfNeeded()
                return
            }
            if self.launchDaemon() {
                for _ in 0..<20 {
                    if (try? self.control.send(.ping)) != nil { break }
                    usleep(100_000)
                }
            }
            self.refreshStatus()
            self.openDashboardOnLaunchIfNeeded()
        }
    }

    /// The tray is LSUIElement (menu-bar only): without a window on launch,
    /// double-clicking the app in Finder looks like nothing happened. Match
    /// the Go desktop app, which shows its window on launch.
    private func openDashboardOnLaunchIfNeeded() {
        DispatchQueue.main.async { [weak self] in
            guard let self, !self.openedDashboardOnLaunch else { return }
            self.openedDashboardOnLaunch = true
            self.openDashboard(nil)
        }
    }

    private func refreshStatusOnly() {
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.refreshStatus()
        }
    }

    private func refreshStatus() {
        do {
            let response = try control.send(.ping)
            DispatchQueue.main.async {
                self.running = response.ok
                if let port = response.port { self.currentPort = port }
                self.updateMenuState()
            }
        } catch {
            DispatchQueue.main.async {
                self.running = false
                self.updateMenuState()
            }
        }
    }

    // MARK: - Daemon / helper discovery

    private func launchDaemon() -> Bool {
        guard let path = Self.discoverTool(
            envKey: "LAPWINGD_PATH",
            bundleRelative: "Contents/Helpers/lapwingd",
            names: ["lapwingd"]
        ) else {
            return false
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: path)
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        process.environment = ProcessInfo.processInfo.environment
        do {
            try process.run()
            daemonProcess = process
            return true
        } catch {
            return false
        }
    }

    private static func discoverTool(envKey: String, bundleRelative: String, names: [String]) -> String? {
        let fm = FileManager.default
        let env = ProcessInfo.processInfo.environment[envKey]
        if let env, fm.isExecutableFile(atPath: env) { return env }

        let bundleURL = Bundle.main.bundleURL
        let bundled = bundleURL.appendingPathComponent(bundleRelative).path
        if fm.isExecutableFile(atPath: bundled) { return bundled }

        let executableDir = URL(fileURLWithPath: CommandLine.arguments[0])
            .resolvingSymlinksInPath()
            .deletingLastPathComponent()

        var directories: [URL] = [executableDir]
        directories.append(executableDir.appendingPathComponent("../Helpers"))
        directories.append(executableDir.appendingPathComponent("../../Helpers"))
        // repo-root development layouts: macos/.build/<config>/OpenLapwingTray
        directories.append(executableDir.appendingPathComponent("../../../rust/target/release"))
        directories.append(executableDir.appendingPathComponent("../../../rust/target/debug"))

        for directory in directories {
            for name in names {
                let candidate = directory.appendingPathComponent(name).path
                if fm.isExecutableFile(atPath: candidate) { return candidate }
            }
        }
        return nil
    }

    // MARK: - Actions

    @objc private func copyAddress(_ sender: Any?) {
        guard running else { return }
        let address = "http://127.0.0.1:\(currentPort)"
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(address, forType: .string)
    }

    @objc private func openDashboard(_ sender: Any?) {
        guard let path = Self.discoverTool(
            envKey: "LAPWING_UI_PATH",
            bundleRelative: "Contents/Helpers/OpenLapwingUI",
            names: ["OpenLapwingUI"]
        ) else {
            let alert = NSAlert()
            alert.messageText = t("open_dashboard", fallback: "Open Dashboard")
            alert.informativeText = t(
                "ui_not_installed",
                fallback: "OpenLapwingUI is not installed in Contents/Helpers/OpenLapwingUI."
            )
            alert.runModal()
            return
        }
        let targetPath = URL(fileURLWithPath: path).standardizedFileURL.path
        uiExecutablePath = targetPath
        if let runningUI = NSWorkspace.shared.runningApplications.first(where: {
            $0.executableURL?.standardizedFileURL.path == targetPath
        }) {
            runningUI.activate()
            return
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: path)
        var env = ProcessInfo.processInfo.environment
        env["LAPWING_TRAY_PID"] = String(ProcessInfo.processInfo.processIdentifier)
        process.environment = env
        process.terminationHandler = { [weak self] _ in
            DispatchQueue.main.async {
                self?.shutdownAndTerminateTray()
            }
        }
        do {
            try process.run()
            uiProcess = process
        } catch {
            let alert = NSAlert()
            alert.messageText = t("startup_error_title", fallback: "OpenLapwing Startup Failed")
            alert.informativeText = error.localizedDescription
            alert.runModal()
        }
    }

    @objc private func reloadGateway(_ sender: Any?) {
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            guard let self else { return }
            _ = try? self.control.send(.reload)
            self.refreshStatus()
        }
    }

    @objc private func selectLanguage(_ sender: NSMenuItem) {
        guard let code = sender.representedObject as? String else { return }
        UserDefaults.standard.set(code, forKey: "LAPWING_LOCALE")
        loadL10n()
        buildMenu()
        if running {
            let port = currentPort
            Task.detached {
                _ = try? await AdminClient(port: port).saveUISettings(language: code)
            }
        }
    }

    @objc private func toggleLaunchAtLogin(_ sender: Any?) {
        guard #available(macOS 13.0, *) else { return }
        let service = SMAppService.mainApp
        do {
            if service.status == .enabled {
                try service.unregister()
            } else {
                try service.register()
            }
        } catch {
            let alert = NSAlert()
            alert.messageText = t("launch_at_login", fallback: "Launch at Login")
            alert.informativeText = error.localizedDescription
            alert.runModal()
        }
        refreshLoginItem()
    }

    private func refreshLoginItem() {
        guard #available(macOS 13.0, *) else {
            loginItem.isEnabled = false
            return
        }
        loginItem.state = (SMAppService.mainApp.status == .enabled) ? .on : .off
    }

    @objc private func quitApp(_ sender: Any?) {
        shutdownAndTerminateTray()
    }

    // MARK: - Status item visibility (macOS 26/27 Tahoe Control Center)

    /// Menu bar visibility probe required by the M5/M6 spec.
    public func isStatusItemVisible() -> Bool {
        guard let window = statusItem.button?.window else { return false }
        return window.frame.origin.y >= 0
    }

    // MARK: - Localization helpers

    private func loadL10n() {
        let defaults = UserDefaults.standard
        if let saved = defaults.string(forKey: "LAPWING_LOCALE") {
            l10n = L10n(locale: saved, bundle: .main)
        }
        if l10n == nil {
            l10n = L10n(bundle: .main)
        }
    }

    private func t(_ key: String, fallback: String) -> String {
        l10n?.t(key, fallback: fallback) ?? fallback
    }

    private func format(_ key: String, fallback: String, _ arg: String) -> String {
        // Locale templates come from the Go desktop strings and use Go-style
        // `%s` placeholders. Swift's String(format:) needs `%@` for a Swift
        // String; passing a String to `%s` is undefined behavior and crashes.
        let template = t(key, fallback: fallback).replacingOccurrences(of: "%s", with: "%@")
        return String(format: template, arg)
    }

    private static func languageTitle(_ code: String) -> String {
        switch code {
        case "en": return "English"
        case "zh": return "简体中文"
        case "zh-TW": return "繁體中文"
        case "ru": return "Русский"
        case "fr": return "Français"
        case "pt": return "Português"
        case "es": return "Español"
        case "ja": return "日本語"
        case "tr": return "Türkçe"
        case "de": return "Deutsch"
        case "nl": return "Nederlands"
        case "id": return "Bahasa Indonesia"
        case "fi": return "Suomi"
        default: return code
        }
    }
}

let application = NSApplication.shared
let delegate = AppDelegate()
application.delegate = delegate
application.run()
