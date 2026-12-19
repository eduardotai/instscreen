package sfu

import (
	"testing"

	"github.com/pion/webrtc/v4"
)

// Audio and video from one publisher must share StreamID so the viewer groups
// them for A/V sync (MSID / the same RTCP CNAME on the subscriber PC).
func TestAudioVideoShareStreamID(t *testing.T) {
	a := newPublication("sess-host", "audio", webrtc.RTPCodecTypeAudio)
	v := newPublication("sess-host", "video", webrtc.RTPCodecTypeVideo)
	at, err := a.localTrack()
	if err != nil {
		t.Fatal(err)
	}
	vt, err := v.localTrack()
	if err != nil {
		t.Fatal(err)
	}
	if at.StreamID() != vt.StreamID() {
		t.Fatalf("stream IDs diverged: audio=%q video=%q", at.StreamID(), vt.StreamID())
	}
	if at.StreamID() != "sess-host" {
		t.Fatalf("stream id %q, want publisher session id", at.StreamID())
	}
	if at.Codec().ClockRate != 48000 {
		t.Fatalf("opus clock %d", at.Codec().ClockRate)
	}
	if vt.Codec().ClockRate != 90000 {
		t.Fatalf("h264 clock %d", vt.Codec().ClockRate)
	}
}

func TestInferKindFromTrackName(t *testing.T) {
	if inferKind("audio", "", 0) != webrtc.RTPCodecTypeAudio {
		t.Fatal("audio name")
	}
	if inferKind("video", "", 0) != webrtc.RTPCodecTypeVideo {
		t.Fatal("video name")
	}
	if inferKind("cam", "audio", 0) != webrtc.RTPCodecTypeAudio {
		t.Fatal("kind hint wins")
	}
}
