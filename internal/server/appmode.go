package server

import "strings"

// normalizeAppMode returns "desktop" or "cli".
func normalizeAppMode(raw string) string {
	if strings.EqualFold(strings.TrimSpace(raw), "desktop") {
		return "desktop"
	}
	return "cli"
}

// SetAppMode records the runtime mode ("desktop" or "cli").
func (s *Server) SetAppMode(mode string) {
	s.mu.Lock()
	s.appMode = normalizeAppMode(mode)
	s.mu.Unlock()
}

func (s *Server) getAppMode() string {
	s.mu.RLock()
	mode := s.appMode
	s.mu.RUnlock()
	return normalizeAppMode(mode)
}
