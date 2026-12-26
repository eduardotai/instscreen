package api_test

import (
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/eduardotai/instscreen/sfu/internal/api"
	"github.com/eduardotai/instscreen/sfu/internal/config"
	"github.com/eduardotai/instscreen/sfu/internal/sfu"
	"github.com/pion/transport/v3"
	"github.com/pion/transport/v3/stdnet"
	"github.com/pion/webrtc/v4"
)

// deafNet loses the first DTLS alert that arrives on each socket.
type deafNet struct{ transport.Net }

type deafConn struct {
	transport.UDPConn
	lost bool
}

func (n deafNet) ListenUDP(network string, addr *net.UDPAddr) (transport.UDPConn, error) {
	c, err := n.Net.ListenUDP(network, addr)
	return &deafConn{UDPConn: c}, err
}

func (c *deafConn) ReadFrom(p []byte) (int, net.Addr, error) {
	for {
		n, from, err := c.UDPConn.ReadFrom(p)
		if err != nil || c.lost || n == 0 || p[0] != 21 {
			return n, from, err
		}
		c.lost = true
	}
}

func TestViewerHearsAboutTheEndWhenTheFirstGoodbyeIsLost(t *testing.T) {
	// The UDP port range is what production uses.
	cfg := config.Config{
		AppID: testApp, AppSecret: testSecret, ICELite: true, IncludeLoopback: true,
		UDPPortMin: 50000, UDPPortMax: 50999,
		IdleTimeout: 30 * time.Second, SessionTTL: time.Minute, GatherTimeout: 3 * time.Second,
	}
	log := slog.New(slog.NewTextHandler(io.Discard, nil))
	eng, err := sfu.New(cfg, log)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(eng.Close)
	srv := httptest.NewServer(api.New(cfg, eng, log).Handler())
	t.Cleanup(srv.Close)
	call := func(method, path string, body map[string]any) map[string]any {
		st, res := cfFetch(t, srv.URL, method, path, body, testSecret)
		if st != http.StatusOK && st != http.StatusCreated {
			t.Fatalf("%s %s: %d %+v", method, path, st, res)
		}
		return res
	}
	session := func() string { return call("POST", "/sessions/new", nil)["sessionId"].(string) }

	pub, err := webrtc.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer pub.Close()
	track, err := webrtc.NewTrackLocalStaticRTP(webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeH264, ClockRate: 90000}, "video", "host")
	if err != nil {
		t.Fatal(err)
	}
	if _, err = pub.AddTrack(track); err != nil {
		t.Fatal(err)
	}
	offer, err := pub.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	sd := gathered(t, pub, offer)
	pubID := session()
	res := call("POST", "/sessions/"+pubID+"/tracks/new", map[string]any{
		"sessionDescription": sd,
		"tracks":             []map[string]any{{"location": "local", "mid": pub.GetTransceivers()[0].Mid(), "trackName": "video"}},
	})
	if err := pub.SetRemoteDescription(asSDP(t, res["sessionDescription"])); err != nil {
		t.Fatal(err)
	}
	waitConnected(t, pub)

	std, err := stdnet.NewNet()
	if err != nil {
		t.Fatal(err)
	}
	se := webrtc.SettingEngine{}
	se.SetNet(deafNet{std})
	sub, err := webrtc.NewAPI(webrtc.WithSettingEngine(se)).NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	defer sub.Close()
	subID := session()
	res = call("POST", "/sessions/"+subID+"/tracks/new", map[string]any{
		"tracks": []map[string]any{{"location": "remote", "sessionId": pubID, "trackName": "video"}},
	})
	if err := sub.SetRemoteDescription(asSDP(t, res["sessionDescription"])); err != nil {
		t.Fatal(err)
	}
	answer, err := sub.CreateAnswer(nil)
	if err != nil {
		t.Fatal(err)
	}
	call("PUT", "/sessions/"+subID+"/renegotiate", map[string]any{"sessionDescription": gathered(t, sub, answer)})
	waitConnected(t, sub)

	_ = pub.Close()
	for end := time.Now().Add(2 * time.Second); sub.ConnectionState() == webrtc.PeerConnectionStateConnected; time.Sleep(5 * time.Millisecond) {
		if time.Now().After(end) {
			t.Fatal("the viewer still thinks it is connected")
		}
	}
}
