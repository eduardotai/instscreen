package api_test

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/rtp"
	"github.com/pion/webrtc/v4"
)

func TestPublishPlayAnswerRTPAndPLI(t *testing.T) {
	eng, srv := testEngine(t)

	h264 := webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeH264, ClockRate: 90000}
	opus := webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus, ClockRate: 48000, Channels: 2}

	pubPC, err := webrtc.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer pubPC.Close()
	videoTrack, err := webrtc.NewTrackLocalStaticRTP(h264, "video", "host")
	if err != nil {
		t.Fatal(err)
	}
	audioTrack, err := webrtc.NewTrackLocalStaticRTP(opus, "audio", "host")
	if err != nil {
		t.Fatal(err)
	}
	vSender, err := pubPC.AddTrack(videoTrack)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := pubPC.AddTrack(audioTrack); err != nil {
		t.Fatal(err)
	}
	gotPLI := make(chan struct{}, 4)
	go readRTCP(vSender, gotPLI)

	offer, err := pubPC.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	gather := webrtc.GatheringCompletePromise(pubPC)
	if err := pubPC.SetLocalDescription(offer); err != nil {
		t.Fatal(err)
	}
	<-gather
	ld := pubPC.LocalDescription()

	var tracks []map[string]any
	for _, tr := range pubPC.GetTransceivers() {
		kind := "video"
		if tr.Receiver() != nil && tr.Receiver().Track() != nil && tr.Receiver().Track().Kind() == webrtc.RTPCodecTypeAudio {
			kind = "audio"
		} else if tr.Sender() != nil && tr.Sender().Track() != nil && tr.Sender().Track().Kind() == webrtc.RTPCodecTypeAudio {
			kind = "audio"
		}
		tracks = append(tracks, map[string]any{
			"location":  "local",
			"mid":       tr.Mid(),
			"trackName": kind,
		})
	}

	st, body := cfFetch(t, srv.URL, "POST", "/sessions/new", nil, testSecret)
	if st != http.StatusCreated {
		t.Fatalf("pub session: %d %+v", st, body)
	}
	pubID := body["sessionId"].(string)

	st, body = cfFetch(t, srv.URL, "POST", "/sessions/"+pubID+"/tracks/new", map[string]any{
		"sessionDescription": map[string]any{"type": ld.Type.String(), "sdp": ld.SDP},
		"tracks":             tracks,
	}, testSecret)
	if st != 200 {
		t.Fatalf("publish: %d %+v", st, body)
	}
	ans := asSDP(t, body["sessionDescription"])
	if ans.Type != webrtc.SDPTypeAnswer {
		t.Fatalf("want answer, got %s", ans.Type)
	}
	if err := pubPC.SetRemoteDescription(ans); err != nil {
		t.Fatal(err)
	}
	waitConnected(t, pubPC)

	subA := newSubscriber(t)
	defer subA.pc.Close()
	subB := newSubscriber(t)
	defer subB.pc.Close()
	play := func(sub *subscriber) string {
		st, body := cfFetch(t, srv.URL, "POST", "/sessions/new", nil, testSecret)
		if st != 201 {
			t.Fatalf("play session: %d %+v", st, body)
		}
		sid := body["sessionId"].(string)
		st, body = cfFetch(t, srv.URL, "POST", "/sessions/"+sid+"/tracks/new", map[string]any{
			"tracks": []map[string]any{
				{"location": "remote", "sessionId": pubID, "trackName": "video"},
				{"location": "remote", "sessionId": pubID, "trackName": "audio"},
			},
		}, testSecret)
		if st != 200 {
			t.Fatalf("play tracks: %d %+v", st, body)
		}
		if body["requiresImmediateRenegotiation"] != true {
			t.Fatalf("requiresImmediateRenegotiation: %+v", body)
		}
		off := asSDP(t, body["sessionDescription"])
		if off.Type != webrtc.SDPTypeOffer {
			t.Fatalf("want offer, got %s", off.Type)
		}
		tk, _ := body["tracks"].([]any)
		if len(tk) < 2 {
			t.Fatalf("tracks: %+v", body["tracks"])
		}
		for _, raw := range tk {
			m := raw.(map[string]any)
			if m["mid"] == nil || m["mid"] == "" {
				t.Fatalf("subscriber mid missing: %+v", m)
			}
			if m["errorCode"] != nil {
				t.Fatalf("track error: %+v", m)
			}
		}
		if err := sub.pc.SetRemoteDescription(off); err != nil {
			t.Fatal(err)
		}
		answer, err := sub.pc.CreateAnswer(nil)
		if err != nil {
			t.Fatal(err)
		}
		g := webrtc.GatheringCompletePromise(sub.pc)
		if err := sub.pc.SetLocalDescription(answer); err != nil {
			t.Fatal(err)
		}
		<-g
		ad := sub.pc.LocalDescription()
		st, body = cfFetch(t, srv.URL, "PUT", "/sessions/"+sid+"/renegotiate", map[string]any{
			"sessionDescription": map[string]any{"type": ad.Type.String(), "sdp": ad.SDP},
		}, testSecret)
		if st != 200 {
			t.Fatalf("answer: %d %+v", st, body)
		}
		waitConnected(t, sub.pc)
		return sid
	}
	sidA := play(subA)
	_ = play(subB)

	opaque := []byte{0x00, 0x00, 0x00, 0x01, 0x65, 0xDE, 0xAD, 0xBE, 0xEF, 0xC0, 0xFF, 0xEE, 0x01, 0x02, 0x03, 0x04}
	audioOpaque := []byte{0xFC, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88}

	deadline := time.Now().Add(8 * time.Second)
	var seq uint16 = 1
	var ts uint32 = 90_000
	matched := false
	for time.Now().Before(deadline) {
		_ = videoTrack.WriteRTP(&rtp.Packet{
			Header:  rtp.Header{Version: 2, PayloadType: 102, SequenceNumber: seq, Timestamp: ts, SSRC: 0x1111},
			Payload: opaque,
		})
		_ = audioTrack.WriteRTP(&rtp.Packet{
			Header:  rtp.Header{Version: 2, PayloadType: 111, SequenceNumber: seq, Timestamp: ts / 2, SSRC: 0x2222},
			Payload: audioOpaque,
		})
		seq++
		ts += 3000
		if bytes.Equal(subA.lastVideo(), opaque) && bytes.Equal(subB.lastVideo(), opaque) &&
			bytes.Equal(subA.lastAudio(), audioOpaque) && bytes.Equal(subB.lastAudio(), audioOpaque) {
			matched = true
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	if !matched {
		t.Fatalf("payloads not forwarded intact\n video A=%x B=%x want=%x\n audio A=%x B=%x want=%x",
			subA.lastVideo(), subB.lastVideo(), opaque, subA.lastAudio(), subB.lastAudio(), audioOpaque)
	}

	select {
	case <-gotPLI:
		// initial PLI on subscribe
	case <-time.After(5 * time.Second):
		t.Fatal("publisher did not receive forwarded PLI/FIR after subscribe")
	}

	// Subscriber-originated PLI (late joiner / loss).
	if ssrc := subA.videoSSRC(); ssrc != 0 {
		_ = subA.pc.WriteRTCP([]rtcp.Packet{&rtcp.PictureLossIndication{MediaSSRC: ssrc}})
	}
	select {
	case <-gotPLI:
	case <-time.After(5 * time.Second):
		t.Fatal("publisher did not receive PLI forwarded from subscriber")
	}

	st, gbody := cfFetch(t, srv.URL, "GET", "/sessions/"+pubID, nil, testSecret)
	if st != 200 {
		t.Fatalf("get session %d %+v", st, gbody)
	}

	st, live := cfFetch(t, srv.URL, "GET", "/sessions/"+sidA, nil, testSecret)
	liveBytes, _ := live["egressBytes"].(float64)
	if st != 200 || live["connectionState"] != "connected" || liveBytes <= 0 {
		t.Fatalf("live subscriber state %d %+v", st, live)
	}

	// Only the publisher leaves: its viewers must be closed too, not left on a frozen picture.
	_ = pubPC.Close()

	deadline = time.Now().Add(8 * time.Second)
	for time.Now().Before(deadline) {
		sessions, _ := eng.Stats()
		if sessions == 0 {
			var done map[string]any
			for i := 0; i < 40; i++ {
				if st, done = cfFetch(t, srv.URL, "GET", "/sessions/"+sidA, nil, testSecret); st == 200 {
					break
				}
				time.Sleep(50 * time.Millisecond)
			}
			finalBytes, _ := done["egressBytes"].(float64)
			if st != 200 || done["connectionState"] != "closed" || finalBytes < liveBytes {
				t.Fatalf("closed subscriber state %d %+v (live %v)", st, done, liveBytes)
			}
			gone := time.Now().Add(5 * time.Second)
			for subA.pc.ConnectionState() == webrtc.PeerConnectionStateConnected {
				if time.Now().After(gone) {
					t.Fatal("subscriber still connected after its publisher left")
				}
				time.Sleep(20 * time.Millisecond)
			}
			res, _ := http.Get(srv.URL + "/health")
			raw, _ := io.ReadAll(res.Body)
			res.Body.Close()
			if !bytes.Contains(raw, []byte(`"ok":true`)) {
				t.Fatalf("health %s", raw)
			}
			return
		}
		time.Sleep(50 * time.Millisecond)
	}
	nSess, nTracks := eng.Stats()
	t.Fatalf("sessions leaked: sessions=%d tracks=%d sidA=%s", nSess, nTracks, sidA)
}

type subscriber struct {
	pc    *webrtc.PeerConnection
	mu    sync.Mutex
	vpay  []byte
	apay  []byte
	vssrc uint32
}

func newSubscriber(t *testing.T) *subscriber {
	t.Helper()
	pc, err := webrtc.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	s := &subscriber{pc: pc}
	pc.OnTrack(func(tr *webrtc.TrackRemote, recv *webrtc.RTPReceiver) {
		go func() { _, _, _ = recv.Read(make([]byte, 1500)) }()
		if tr.Kind() == webrtc.RTPCodecTypeVideo {
			s.mu.Lock()
			s.vssrc = uint32(tr.SSRC())
			s.mu.Unlock()
		}
		go func() {
			for {
				pkt, _, err := tr.ReadRTP()
				if err != nil {
					return
				}
				cp := append([]byte(nil), pkt.Payload...)
				s.mu.Lock()
				if tr.Kind() == webrtc.RTPCodecTypeAudio {
					s.apay = cp
				} else {
					s.vpay = cp
				}
				s.mu.Unlock()
			}
		}()
	})
	return s
}

func (s *subscriber) lastVideo() []byte {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]byte(nil), s.vpay...)
}

func (s *subscriber) lastAudio() []byte {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]byte(nil), s.apay...)
}

func (s *subscriber) videoSSRC() uint32 {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.vssrc
}

func waitConnected(t *testing.T, pc *webrtc.PeerConnection) {
	t.Helper()
	done := make(chan error, 1)
	pc.OnConnectionStateChange(func(st webrtc.PeerConnectionState) {
		switch st {
		case webrtc.PeerConnectionStateConnected:
			select {
			case done <- nil:
			default:
			}
		case webrtc.PeerConnectionStateFailed, webrtc.PeerConnectionStateClosed:
			select {
			case done <- errState(st):
			default:
			}
		}
	})
	if pc.ConnectionState() == webrtc.PeerConnectionStateConnected {
		return
	}
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(10 * time.Second):
		t.Fatalf("timeout connected (state=%s)", pc.ConnectionState())
	}
}

type stateErr webrtc.PeerConnectionState

func errState(st webrtc.PeerConnectionState) error { return stateErr(st) }
func (e stateErr) Error() string                   { return "connection " + webrtc.PeerConnectionState(e).String() }

func asSDP(t *testing.T, v any) webrtc.SessionDescription {
	t.Helper()
	b, err := json.Marshal(v)
	if err != nil {
		t.Fatal(err)
	}
	var sd webrtc.SessionDescription
	if err := json.Unmarshal(b, &sd); err != nil {
		t.Fatalf("sdp %s: %s", err, b)
	}
	return sd
}

func readRTCP(sender *webrtc.RTPSender, gotPLI chan struct{}) {
	buf := make([]byte, 1500)
	for {
		n, _, err := sender.Read(buf)
		if err != nil {
			return
		}
		pkts, err := rtcp.Unmarshal(buf[:n])
		if err != nil {
			continue
		}
		for _, p := range pkts {
			switch p.(type) {
			case *rtcp.PictureLossIndication, *rtcp.FullIntraRequest:
				select {
				case gotPLI <- struct{}{}:
				default:
				}
			}
		}
	}
}
