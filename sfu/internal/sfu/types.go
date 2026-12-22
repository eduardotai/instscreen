package sfu

import "github.com/pion/webrtc/v4"

// SessionDescription is the Cloudflare Realtime SDP object.
type SessionDescription struct {
	Type string `json:"type"`
	SDP  string `json:"sdp"`
}

// TrackObject is one entry in tracks/new, tracks/close, or GET session.
type TrackObject struct {
	Location         string `json:"location,omitempty"`
	Mid              string `json:"mid,omitempty"`
	SessionID        string `json:"sessionId,omitempty"`
	TrackName        string `json:"trackName,omitempty"`
	Kind             string `json:"kind,omitempty"`
	Status           string `json:"status,omitempty"`
	ErrorCode        string `json:"errorCode,omitempty"`
	ErrorDescription string `json:"errorDescription,omitempty"`
}

// TracksRequest is POST .../tracks/new.
type TracksRequest struct {
	SessionDescription *SessionDescription `json:"sessionDescription,omitempty"`
	Tracks             []TrackObject       `json:"tracks"`
	AutoDiscover       bool                `json:"autoDiscover,omitempty"`
}

// TracksResponse is the Cloudflare TracksResponse.
type TracksResponse struct {
	ErrorCode                      string              `json:"errorCode,omitempty"`
	ErrorDescription               string              `json:"errorDescription,omitempty"`
	Error                          string              `json:"error,omitempty"`
	RequiresImmediateRenegotiation bool                `json:"requiresImmediateRenegotiation"`
	SessionDescription             *SessionDescription `json:"sessionDescription,omitempty"`
	Tracks                         []TrackObject       `json:"tracks,omitempty"`
}

// RenegotiateRequest is PUT .../renegotiate.
type RenegotiateRequest struct {
	SessionDescription *SessionDescription `json:"sessionDescription"`
}

// CloseTracksRequest is PUT .../tracks/close.
type CloseTracksRequest struct {
	Tracks             []TrackObject       `json:"tracks"`
	SessionDescription *SessionDescription `json:"sessionDescription,omitempty"`
	Force              bool                `json:"force"`
}

// SessionState is GET .../sessions/{id}.
type SessionState struct {
	Tracks          []TrackObject `json:"tracks"`
	BytesReceived   uint64        `json:"bytesReceived,omitempty"`
	BytesSent       uint64        `json:"bytesSent,omitempty"`
	ConnectionState string        `json:"connectionState,omitempty"`
	// EgressBytes is what this session's transport really sent to its peer. Always present, so
	// the Worker can tell a real zero from an SFU that does not report it.
	EgressBytes uint64 `json:"egressBytes"`
}

func apiSDP(sd *webrtc.SessionDescription) *SessionDescription {
	if sd == nil {
		return nil
	}
	return &SessionDescription{Type: sd.Type.String(), SDP: sd.SDP}
}

func pionSDP(sd SessionDescription) webrtc.SessionDescription {
	var t webrtc.SDPType
	switch sd.Type {
	case "offer":
		t = webrtc.SDPTypeOffer
	case "answer":
		t = webrtc.SDPTypeAnswer
	case "pranswer":
		t = webrtc.SDPTypePranswer
	case "rollback":
		t = webrtc.SDPTypeRollback
	}
	return webrtc.SessionDescription{Type: t, SDP: sd.SDP}
}
