package sfu

import (
	"testing"

	"github.com/pion/webrtc/v4"
)

func BenchmarkForwardRTP(b *testing.B) {
	pub := newPublication("bench-pub", "video", webrtc.RTPCodecTypeVideo)
	if _, err := pub.localTrack(); err != nil {
		b.Fatal(err)
	}
	// Minimal valid 12-byte RTP header + 1188-byte H.264 payload (~1200B MTU packet).
	pkt := make([]byte, 1200)
	pkt[0] = 0x80 // V=2
	pkt[1] = 102  // H.264 payload type
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if err := pub.forwardRTP(pkt); err != nil {
			b.Fatal(err)
		}
	}
}

func TestRecordFinalCompactsBackingSlice(t *testing.T) {
	e := &Engine{
		final: make(map[string]uint64),
	}
	for i := 0; i < maxFinal*3; i++ {
		e.recordFinal(newID(), uint64(i))
	}
	if got := len(e.final); got != maxFinal {
		t.Fatalf("len(final) = %d, want %d", got, maxFinal)
	}
	if got := len(e.finalOrder); got != maxFinal {
		t.Fatalf("len(finalOrder) = %d, want %d", got, maxFinal)
	}
	if got := cap(e.finalOrder); got >= 2*maxFinal {
		t.Fatalf("cap(finalOrder) = %d, expected compaction below %d", got, 2*maxFinal)
	}
}
