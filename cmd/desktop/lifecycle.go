package main

import (
	"context"
	"log"
	"os"
	"sync"
	"sync/atomic"
	"time"

	"github.com/egoist/mygo"

	"github.com/openlapwing/openlapwing/internal/eventbus"
	"github.com/openlapwing/openlapwing/internal/gateway"
)

const (
	EventShowWindow eventbus.EventKey = "desktop:window:show"
	EventHideWindow eventbus.EventKey = "desktop:window:hide"
	EventQuitApp    eventbus.EventKey = "desktop:app:quit"

	// windowReleaseDelay gives the native close event that hid the window
	// time to unwind before the webview is torn down.
	windowReleaseDelay = 100 * time.Millisecond
)

type AppCoordinator struct {
	bus        *eventbus.EventBus
	gw         *gateway.Gateway
	quitting   atomic.Bool
	quitMu     sync.Mutex
	quitActive bool
	quitCancel context.CancelFunc
	uiMu       sync.Mutex
	win        *mygo.Window
	tray       *mygo.Tray
	// windowFactory builds the main window; set once from main.go when the
	// application is ready. bounds is the geometry to restore, if any.
	windowFactory func(bounds mygo.Rectangle, restore bool) *mygo.Window
	// lastBounds keeps the geometry of a window released while hidden, so
	// reopening it looks seamless.
	lastBounds    mygo.Rectangle
	hasLastBounds bool
}

func NewAppCoordinator(bus *eventbus.EventBus, gw *gateway.Gateway) *AppCoordinator {
	c := &AppCoordinator{
		bus: bus,
		gw:  gw,
	}
	c.registerSubscribers()
	return c
}

func (c *AppCoordinator) Bus() *eventbus.EventBus {
	return c.bus
}

// SetWindowFactory installs the single main-window creation path used at
// startup, after a dock activation and when the tray reopens the window.
func (c *AppCoordinator) SetWindowFactory(f func(bounds mygo.Rectangle, restore bool) *mygo.Window) {
	c.uiMu.Lock()
	c.windowFactory = f
	c.uiMu.Unlock()
}

func (c *AppCoordinator) SetWindow(w *mygo.Window) {
	c.uiMu.Lock()
	c.win = w
	c.uiMu.Unlock()
}

func (c *AppCoordinator) getWindow() *mygo.Window {
	c.uiMu.Lock()
	defer c.uiMu.Unlock()
	return c.win
}

func (c *AppCoordinator) SetTray(t *mygo.Tray) {
	c.uiMu.Lock()
	c.tray = t
	c.uiMu.Unlock()
}

func (c *AppCoordinator) DestroyTray() {
	c.uiMu.Lock()
	t := c.tray
	c.tray = nil
	c.uiMu.Unlock()
	if t != nil {
		t.Destroy()
	}
}

// MinimizeToTrayEnabled reports whether closing the window hides it to the
// tray instead of quitting.
func (c *AppCoordinator) MinimizeToTrayEnabled() bool {
	return c.gw != nil && c.gw.Server != nil && c.gw.Server.ConfigSnapshot().IsMinimizeToTrayEnabled()
}

// ensureWindow returns the main window, recreating it when it was released
// while hidden in the tray. Main thread only: it creates native windows.
func (c *AppCoordinator) ensureWindow() *mygo.Window {
	if win := c.getWindow(); win != nil && !win.IsDestroyed() {
		return win
	}
	c.uiMu.Lock()
	factory := c.windowFactory
	bounds, restore := c.lastBounds, c.hasLastBounds
	c.uiMu.Unlock()
	if factory == nil {
		return nil
	}
	win := factory(bounds, restore)
	if win == nil || win.IsDestroyed() {
		return nil
	}
	c.SetWindow(win)
	log.Printf("[Desktop] window created (webview ready, restore_geometry=%t)", restore)
	return win
}

// EvalInPage runs JavaScript in the main window's page, doing nothing when
// the window is released (hidden to the tray) or has no page. Page methods
// are safe from any goroutine; the window pointer is read under uiMu.
func (c *AppCoordinator) EvalInPage(js string) {
	win := c.getWindow()
	if win == nil || win.IsDestroyed() {
		return
	}
	if page := win.Page(); page != nil {
		_, _ = page.Eval(js)
	}
}

// scheduleWindowRelease destroys the hidden window after the native close
// event that hid it has returned: destroying it from inside the OnClose
// callback stack would tear the webview down under the event dispatch.
func (c *AppCoordinator) scheduleWindowRelease() {
	time.AfterFunc(windowReleaseDelay, func() {
		mygo.RunOnMain(c.releaseWindow)
	})
}

// shouldReleaseWindow reports whether the hidden main window may be
// destroyed: not while quitting, only with minimize-to-tray on, and only for
// a live, hidden window.
func shouldReleaseWindow(quitting, minimizeToTray, destroyed, visible bool) bool {
	return !quitting && minimizeToTray && !destroyed && !visible
}

// releaseWindow frees the webview of the hidden main window and remembers its
// geometry for the next ensureWindow. Main thread only.
func (c *AppCoordinator) releaseWindow() {
	win := c.getWindow()
	if win == nil {
		return
	}
	// Window calls stay outside uiMu: they may run native code that re-enters
	// the main loop. The window is only ever created or destroyed on the main
	// thread, so these checks cannot race with another release or recreate.
	if !shouldReleaseWindow(c.quitting.Load(), c.MinimizeToTrayEnabled(), win.IsDestroyed(), win.IsVisible()) {
		return
	}
	bounds := win.Bounds()
	win.Destroy()
	// Re-check the pointer after Destroy: a nested main-loop callback could
	// have replaced the window meanwhile, and a stale pointer must not clobber
	// the new one.
	c.uiMu.Lock()
	if c.win == win {
		c.win = nil
		if bounds.Width > 0 && bounds.Height > 0 {
			c.lastBounds = bounds
			c.hasLastBounds = true
		}
	}
	c.uiMu.Unlock()
	log.Printf("[Desktop] window destroyed (webview released, bounds=%dx%d+%d+%d)", bounds.Width, bounds.Height, bounds.X, bounds.Y)
}

func (c *AppCoordinator) IsQuitting() bool {
	return c.quitting.Load()
}

func (c *AppCoordinator) SetQuitting(v bool) {
	c.quitting.Store(v)
}

// CancelWatchdog cancels the 5-second forced-exit watchdog once shutdown completes or is aborted.
func (c *AppCoordinator) CancelWatchdog() {
	c.quitMu.Lock()
	if c.quitCancel != nil {
		c.quitCancel()
		c.quitCancel = nil
	}
	c.quitMu.Unlock()
}

// CancelQuit reverts quit state and cancels the forced-exit watchdog when the OS cancels termination.
func (c *AppCoordinator) CancelQuit() {
	c.quitting.Store(false)
	c.quitMu.Lock()
	if c.quitCancel != nil {
		c.quitCancel()
		c.quitCancel = nil
	}
	c.quitActive = false
	c.quitMu.Unlock()
}

func (c *AppCoordinator) EmitShowWindow(source string) {
	if c.quitting.Load() {
		return
	}
	c.bus.Emit(EventShowWindow, source)
}

// EmitQuit initiates shutdown idempotently while a quit sequence is active; can be re-triggered if canceled.
func (c *AppCoordinator) EmitQuit(source string) {
	c.quitMu.Lock()
	if c.quitActive {
		c.quitMu.Unlock()
		return
	}
	c.quitActive = true
	c.quitting.Store(true)
	watchCtx, cancel := context.WithCancel(context.Background())
	c.quitCancel = cancel
	c.quitMu.Unlock()

	c.bus.Emit(EventQuitApp, quitRequest{source: source, ctx: watchCtx})
}

type quitRequest struct {
	source string
	ctx    context.Context
}

func (c *AppCoordinator) registerSubscribers() {
	c.bus.Subscribe(EventShowWindow, func(payload interface{}) {
		mygo.RunOnMain(func() {
			if c.quitting.Load() {
				return
			}
			if mygo.App.IsHidden() {
				mygo.App.Show()
			}
			win := c.ensureWindow()
			if win == nil {
				return
			}
			if win.IsMinimized() {
				win.Restore()
			}
			win.Show()
			win.Focus()
			mygo.App.Focus()
		})
	})

	c.bus.Subscribe(EventHideWindow, func(payload interface{}) {
		mygo.RunOnMain(func() {
			if c.quitting.Load() {
				return
			}
			win := c.getWindow()
			if win == nil || win.IsDestroyed() {
				return
			}
			win.Hide()
			if c.MinimizeToTrayEnabled() {
				c.scheduleWindowRelease()
			}
		})
	})

	c.bus.SubscribeAsync(EventQuitApp, func(payload interface{}) {
		req, ok := payload.(quitRequest)
		source := "unknown"
		watchCtx := context.Background()
		if ok {
			source = req.source
			watchCtx = req.ctx
		}
		log.Printf("[Desktop] quit requested (source=%s), shutting down", source)

		c.quitting.Store(true)

		// Cancelable 5s fallback watchdog so hung UI teardown cannot block process exit;
		// canceled via watchCtx if OnQuit completes normally or OnQuitCanceled fires.
		go func(ctx context.Context) {
			timer := time.NewTimer(5 * time.Second)
			defer timer.Stop()
			select {
			case <-ctx.Done():
				return
			case <-timer.C:
				if !c.quitting.Load() {
					return
				}
				log.Println("[Desktop] shutdown timed out, forcing exit")
				shutCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
				_ = c.gw.Shutdown(shutCtx)
				cancel()
				os.Exit(0)
			}
		}(watchCtx)

		mygo.RunOnMain(func() {
			if !c.quitting.Load() {
				return
			}
			c.DestroyTray()
			mygo.App.Quit()
		})
	})
}
