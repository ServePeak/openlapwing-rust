package main

import (
	"context"
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"runtime"
	"strings"
	"syscall"
	"time"

	"github.com/egoist/mygo"

	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/eventbus"
	"github.com/openlapwing/openlapwing/internal/gateway"
	"github.com/openlapwing/openlapwing/internal/server"
)

//go:embed locales.json
var localesJSON []byte

type DesktopLocale struct {
	OpenDashboard        string `json:"open_dashboard"`
	CopyAddress          string `json:"copy_address"`
	StatusRunning        string `json:"status_running"`
	Language             string `json:"language"`
	Quit                 string `json:"quit"`
	ToolTip              string `json:"tooltip"`
	SettingsMenu         string `json:"settings_menu"`
	StartupErrorTitle    string `json:"startup_error_title"`
	StartupSetupFailed   string `json:"startup_setup_failed"`
	StartupBindFailed    string `json:"startup_bind_failed"`
	StartupUpgradeFailed string `json:"startup_upgrade_failed"`
}

var trayLanguages = []struct {
	Code  string
	Label string
}{
	{Code: "en", Label: "English"},
	{Code: "zh", Label: "简体中文"},
	{Code: "zh-TW", Label: "繁體中文"},
	{Code: "ru", Label: "Русский"},
	{Code: "fr", Label: "Français"},
	{Code: "pt", Label: "Português"},
	{Code: "es", Label: "Español"},
	{Code: "ja", Label: "日本語"},
	{Code: "tr", Label: "Türkçe"},
	{Code: "de", Label: "Deutsch"},
	{Code: "nl", Label: "Nederlands"},
	{Code: "id", Label: "Bahasa Indonesia"},
	{Code: "fi", Label: "Suomi"},
}

var desktopLocales = loadDesktopLocales()

func loadDesktopLocales() map[string]DesktopLocale {
	locales := make(map[string]DesktopLocale)
	_ = json.Unmarshal(localesJSON, &locales)
	return locales
}

func getDesktopLocale(lang string) DesktopLocale {
	if loc, ok := desktopLocales[lang]; ok {
		return loc
	}
	if loc, ok := desktopLocales["en"]; ok {
		return loc
	}
	return DesktopLocale{
		OpenDashboard:        "Open Dashboard",
		CopyAddress:          "Copy Gateway URL (%s)",
		StatusRunning:        "Status: Running (:%s)",
		Language:             "Language",
		Quit:                 "Quit OpenLapwing",
		ToolTip:              "OpenLapwing is running (%s)",
		SettingsMenu:         "Settings...",
		StartupErrorTitle:    "OpenLapwing Startup Failed",
		StartupSetupFailed:   "Failed to initialize gateway core: %v",
		StartupBindFailed:    "Failed to bind gateway port %s: %v",
		StartupUpgradeFailed: "Could not stop the running older OpenLapwing (v%s). Please quit the older version from the system tray or menu bar, then relaunch OpenLapwing v%s.",
	}
}

func settingsMenuLabel(lang string) string {
	return getDesktopLocale(lang).SettingsMenu
}

func installMacSettingsMenu(lang string, app *AppCoordinator) *mygo.MenuItem {
	settings := &mygo.MenuItem{
		Label: settingsMenuLabel(lang), Accelerator: "Cmd+,",
		Click: func(_ *mygo.MenuItem, _ *mygo.Window) {
			app.EmitShowWindow("settings_menu")
			app.EvalInPage("window.dispatchEvent(new Event('lapwing:settings'))")
		},
	}
	mygo.App.SetMenu(mygo.NewMenu([]*mygo.MenuItem{
		{Role: mygo.RoleAppMenu, Submenu: []*mygo.MenuItem{
			{Role: mygo.RoleAbout}, mygo.Separator(), settings, mygo.Separator(),
			{Role: mygo.RoleServices}, mygo.Separator(), {Role: mygo.RoleHide},
			{Role: mygo.RoleHideOthers}, {Role: mygo.RoleUnhide}, mygo.Separator(), {Role: mygo.RoleQuit},
		}},
		{Role: mygo.RoleFileMenu}, {Role: mygo.RoleEditMenu}, {Role: mygo.RoleViewMenu}, {Role: mygo.RoleWindowMenu},
	}))
	return settings
}

func buildTrayMenu(currentLang, endpointURL, port string, onLangChange func(string), app *AppCoordinator) *mygo.Menu {
	t := getDesktopLocale(currentLang)

	langSubmenu := make([]*mygo.MenuItem, 0, len(trayLanguages))
	for _, entry := range trayLanguages {
		code := entry.Code
		langSubmenu = append(langSubmenu, &mygo.MenuItem{
			Label:   entry.Label,
			Checked: currentLang == code,
			Click: func(item *mygo.MenuItem, w *mygo.Window) {
				onLangChange(code)
			},
		})
	}

	return mygo.NewMenu([]*mygo.MenuItem{
		{
			Label: t.OpenDashboard,
			Click: func(item *mygo.MenuItem, w *mygo.Window) {
				app.EmitShowWindow("tray_menu")
			},
		},
		{
			Label: fmt.Sprintf(t.CopyAddress, endpointURL),
			Click: func(item *mygo.MenuItem, w *mygo.Window) {
				mygo.Clipboard.WriteText(endpointURL)
			},
		},
		mygo.Separator(),
		{
			Label:    fmt.Sprintf(t.StatusRunning, port),
			Disabled: true,
		},
		mygo.Separator(),
		{
			Label:   t.Language,
			Submenu: langSubmenu,
		},
		mygo.Separator(),
		{
			Label: t.Quit,
			Click: func(item *mygo.MenuItem, w *mygo.Window) {
				app.EmitQuit("tray_menu")
			},
		},
	})
}

func main() {
	gateway.ApplyDefaultGCTuning()
	for _, arg := range os.Args[1:] {
		if arg == "-v" || arg == "--version" || arg == "version" {
			fmt.Printf("OpenLapwing Desktop v%s (%s/%s)\n", server.FullVersion(), runtime.GOOS, runtime.GOARCH)
			return
		}
	}

	startupLocale := getDesktopLocale(config.LoadUISettings().Language)

	// Acquire cross-platform single-instance lock so relaunching while minimized to tray
	// forwards activation to the existing instance via OnSecondInstance.
	// If a strictly older Lapwing version is currently running,
	// gracefully stop the older instance first so launching a newly downloaded version seamlessly
	// upgrades instead of waking the old window and exiting.
	// Keep internal App name as "Lapwing" for single-instance lock and WebView storage compatibility.
	mygo.App.SetName("Lapwing")
	upgradedFrom, upgradeErr := gateway.ReclaimOlderDesktopInstance("config.toml", server.Version)
	if upgradeErr != nil {
		errMsg := fmt.Sprintf(startupLocale.StartupUpgradeFailed, strings.TrimPrefix(upgradedFrom, "v"), strings.TrimPrefix(server.Version, "v"))
		gateway.ShowDesktopError(startupLocale.StartupErrorTitle, errMsg)
		log.Printf("[Desktop] failed to replace older Lapwing (%s -> %s): %v", upgradedFrom, server.Version, upgradeErr)
		os.Exit(1)
	}
	if !mygo.App.RequestSingleInstanceLock() {
		return
	}

	gw, err := gateway.SetupWithOptions("config.toml", gateway.Options{
		AppMode:      "desktop",
		UpgradedFrom: upgradedFrom,
	})
	if err != nil {
		errMsg := fmt.Sprintf(startupLocale.StartupSetupFailed, err)
		gateway.ShowDesktopError(startupLocale.StartupErrorTitle, errMsg)
		log.Fatalf("[Desktop] gateway setup failed: %v", err)
	}

	// Bind the TCP port synchronously before opening the WebView; reclaim an existing
	// Lapwing instance or surface a native error dialog if a third-party process holds it.
	ln, err := gw.ListenOrReclaim()
	if err != nil {
		shutCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		_ = gw.Shutdown(shutCtx)
		cancel()
		errMsg := fmt.Sprintf(startupLocale.StartupBindFailed, gw.Addr, err)
		gateway.ShowDesktopError(startupLocale.StartupErrorTitle, errMsg)
		log.Fatalf("[Desktop] failed to bind gateway address %s: %v", gw.Addr, err)
	}
	if gw.Server != nil && gw.Server.ConfigSnapshot().IsLaunchAtLoginEnabled() {
		if exe, err := os.Executable(); err == nil && !strings.Contains(exe, "go-build") {
			if err := config.SyncLaunchAtLogin(true); err != nil {
				log.Printf("[Desktop] launch-at-login startup sync warning: %v", err)
			}
		}
	}

	bus := eventbus.New()
	app := NewAppCoordinator(bus, gw)
	if gw.Server != nil {
		gw.Server.SetOnStopRequest(func() {
			app.EmitQuit("web_api_stop")
		})
		gw.Server.SetClipboardWriter(func(text string) error {
			mygo.Clipboard.WriteText(text)
			return nil
		})
	}

	// On Unix, mygo.App.Run handles SIGINT/SIGTERM directly; register manually only on Windows.
	if runtime.GOOS == "windows" {
		sigChan := make(chan os.Signal, 1)
		signal.Notify(sigChan, os.Interrupt, syscall.SIGTERM)
		go func() {
			<-sigChan
			app.EmitQuit("os_signal_interrupt")
		}()
	}

	mygo.App.OnBeforeQuit(func(e *mygo.QuitEvent) {
		app.SetQuitting(true)
		app.DestroyTray()
	})
	mygo.App.OnQuitCanceled(func() {
		app.CancelQuit()
	})
	mygo.App.OnQuit(func() {
		app.CancelWatchdog()
		log.Println("[Desktop] OnQuit received, shutting down gateway gracefully")
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		_ = gw.Shutdown(ctx)
	})
	mygo.App.OnActivate(func(hasVisibleWindows bool) {
		app.EmitShowWindow("dock_reopen")
	})
	// Releasing the hidden window destroys the last window, and mygo quits
	// the whole app (dropping the tray icon) when the last window closes
	// unless a handler is registered. The tray keeps the app alive: the
	// window is recreated on demand by ensureWindow. Quitting stays
	// explicit through the tray Quit item or Cmd+Q, which call
	// mygo.App.Quit (guarded by quitting, so this handler never blocks it).
	mygo.App.OnWindowAllClosed(func() {})
	mygo.App.OnSecondInstance(func(args []string, workingDir string) {
		app.EmitShowWindow("second_instance")
	})

	go func() {
		if err := gw.Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
			log.Printf("[Desktop] gateway HTTP server exited: %v", err)
		}
	}()

	uiPort := gw.Config.Port
	if uiPort == "" {
		uiPort = config.DefaultPort
	}
	uiHost := "127.0.0.1"
	if !gw.Config.AllowLAN && gw.Config.Host != "" && gw.Config.Host != "0.0.0.0" {
		uiHost = gw.Config.Host
	}
	dashboardURL := fmt.Sprintf("http://%s:%s/", uiHost, uiPort)
	endpointURL := fmt.Sprintf("http://%s:%s", uiHost, uiPort)

	mygo.App.WhenReady(func() {
		appIcon := generateAppIcon512()
		if mygo.App.Dock != nil && len(appIcon) > 0 {
			_ = mygo.App.Dock.SetIcon(appIcon)
		}

		devToolsMode := mygo.DevToolsDisabled
		if v := strings.TrimSpace(os.Getenv("LAPWING_DEVTOOLS")); v == "1" || strings.EqualFold(v, "true") {
			devToolsMode = mygo.DevToolsEnabled
		}

		// windowFactory is the single creation path for the main window, used at
		// startup, after a dock activation and when the tray reopens the window
		// after its webview was released while hidden.
		app.SetWindowFactory(func(bounds mygo.Rectangle, restore bool) *mygo.Window {
			opts := mygo.WindowOptions{
				Title:         "OpenLapwing",
				URL:           dashboardURL,
				Width:         1320,
				Height:        860,
				MinWidth:      1000,
				MinHeight:     650,
				TitleBarStyle: mygo.TitleBarDefault,
				Page: mygo.PageOptions{
					DevTools: devToolsMode,
				},
			}
			if restore {
				opts.Width, opts.Height = bounds.Width, bounds.Height
				opts.X, opts.Y = bounds.X, bounds.Y
			}
			win := mygo.NewWindow(opts)
			if devToolsMode != mygo.DevToolsEnabled && win.Page() != nil {
				// Suppress browser context menu on non-editable areas without a text selection.
				win.Page().OnContextMenu(func(e *mygo.ContextMenuEvent) {
					if !e.Editable && strings.TrimSpace(e.SelectionText) == "" {
						e.PreventDefault()
					}
				})
			}
			if len(appIcon) > 0 {
				_ = win.SetIcon(appIcon)
			}
			win.OnClose(func(e *mygo.CloseEvent) {
				if app.IsQuitting() {
					return
				}
				// Route window close through EmitQuit when minimize-to-tray is disabled to avoid
				// racing native window teardown against gateway shutdown.
				if !app.MinimizeToTrayEnabled() {
					e.PreventDefault()
					app.EmitQuit("window_x_close_app")
					return
				}
				e.PreventDefault()
				app.Bus().Emit(EventHideWindow, "window_x_click")
			})
			return win
		})

		if win := app.ensureWindow(); win != nil {
			win.Show()
		}

		iconBytes := generateTrayIcon()

		currentLang := config.LoadUISettings().Language

		var settingsMenu *mygo.MenuItem
		if runtime.GOOS == "darwin" {
			settingsMenu = installMacSettingsMenu(currentLang, app)
		}

		var tray *mygo.Tray
		var updateTray func(lang string)

		// onLangChange must not capture the window: it may have been released
		// while hidden and recreated since, so it always targets the current one.
		onLangChange := func(selectedLang string) {
			if selectedLang == currentLang {
				return
			}
			_ = config.SaveUISettings(config.UISettings{Language: selectedLang})
			updateTray(selectedLang)
			app.EvalInPage(fmt.Sprintf("window.__setLanguage && window.__setLanguage('%s')", selectedLang))
		}

		updateTray = func(lang string) {
			currentLang = lang
			if settingsMenu != nil {
				settingsMenu.SetLabel(settingsMenuLabel(lang))
			}
			t := getDesktopLocale(lang)
			if tray != nil {
				tray.SetToolTip(fmt.Sprintf(t.ToolTip, endpointURL))
				tray.SetMenu(buildTrayMenu(lang, endpointURL, uiPort, onLangChange, app))
			}
		}

		initialMenu := buildTrayMenu(currentLang, endpointURL, uiPort, onLangChange, app)

		initTexts := getDesktopLocale(currentLang)
		// On macOS the title is drawn next to the status-bar icon, so keep the
		// menu bar icon-only there; other platforms keep the app label.
		trayTitle := "OpenLapwing"
		if runtime.GOOS == "darwin" {
			trayTitle = ""
		}
		trayOpts := mygo.TrayOptions{
			ID:      "lapwing-tray",
			Title:   trayTitle,
			ToolTip: fmt.Sprintf(initTexts.ToolTip, endpointURL),
			Menu:    initialMenu,
		}
		if len(iconBytes) > 0 {
			trayOpts.Icon = iconBytes
			trayOpts.IconIsTemplate = runtime.GOOS == "darwin"
		}

		createdTray, err := mygo.NewTray(trayOpts)
		if err != nil {
			log.Printf("[Desktop] failed to create system tray: %v", err)
		} else {
			tray = createdTray
			app.SetTray(tray)
			tray.OnClick(func() {
				app.EmitShowWindow("tray_click")
			})
		}

		if gw.Server != nil {
			gw.Server.SetOnLanguageChange(func(newLang string) {
				mygo.RunOnMain(func() {
					updateTray(newLang)
				})
			})
		}

		log.Printf("[Desktop] started (lang=%s, url=%s)", currentLang, dashboardURL)
	})

	runErr := mygo.App.Run()
	log.Println("[Desktop] main loop exited, shutting down")
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	_ = gw.Shutdown(ctx)
	cancel()
	if runErr != nil {
		log.Fatalf("[Desktop] exited with error: %v", runErr)
	}
	os.Exit(0)
}
