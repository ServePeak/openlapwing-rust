package main

import "testing"

func TestShouldReleaseWindow(t *testing.T) {
	tests := []struct {
		name           string
		quitting       bool
		minimizeToTray bool
		destroyed      bool
		visible        bool
		want           bool
	}{
		{name: "hidden window is released", minimizeToTray: true, want: true},
		{name: "quitting keeps the window", quitting: true, minimizeToTray: true, want: false},
		{name: "minimize to tray off keeps the window", want: false},
		{name: "already destroyed window is skipped", minimizeToTray: true, destroyed: true, want: false},
		{name: "visible window is never released", minimizeToTray: true, visible: true, want: false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := shouldReleaseWindow(tt.quitting, tt.minimizeToTray, tt.destroyed, tt.visible)
			if got != tt.want {
				t.Fatalf("shouldReleaseWindow(quitting=%v, minimizeToTray=%v, destroyed=%v, visible=%v) = %v, want %v",
					tt.quitting, tt.minimizeToTray, tt.destroyed, tt.visible, got, tt.want)
			}
		})
	}
}
