package api_test

import (
	"net"
	"net/http"
	"regexp"
	"strconv"
	"sync/atomic"
	"testing"
	"time"

	"github.com/pion/ice/v4"
	"github.com/pion/stun/v3"
	"github.com/pion/webrtc/v4"
)

// lateClient is a client that has not chosen a path yet, like Chrome in its first seconds. The SFU is
// the DTLS client here, so the socket its hello arrives on is the path it uses.
type lateClient struct {
	t                  *testing.T
	sfu                *net.UDPAddr
	ufrag, pwd         string
	theirUfrag, theirs string
}

type path struct {
	conn    *net.UDPConn
	answers bool // answers the SFU's own checks: the path works in both directions
	hellos  atomic.Int32
}

func field(t *testing.T, sdp, re string) string {
	t.Helper()
	m := regexp.MustCompile(re).FindStringSubmatch(sdp)
	if m == nil {
		t.Fatalf("%s not in %s", re, sdp)
	}
	return m[1]
}

func newLateClient(t *testing.T) *lateClient {
	t.Helper()
	_, srv := testEngine(t)
	pc, err := webrtc.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = pc.Close() })
	if _, err = pc.AddTransceiverFromKind(webrtc.RTPCodecTypeVideo, webrtc.RTPTransceiverInit{Direction: webrtc.RTPTransceiverDirectionSendonly}); err != nil {
		t.Fatal(err)
	}
	// Only its SDP is used: it never sends a packet.
	offer, err := pc.CreateOffer(nil)
	if err != nil {
		t.Fatal(err)
	}
	_, ses := cfFetch(t, srv.URL, http.MethodPost, "/sessions/new", nil, testSecret)
	st, res := cfFetch(t, srv.URL, http.MethodPost, "/sessions/"+ses["sessionId"].(string)+"/tracks/new", map[string]any{
		"sessionDescription": map[string]any{"type": "offer", "sdp": offer.SDP},
		"tracks":             []map[string]any{{"location": "local", "mid": "0", "trackName": "video"}},
	}, testSecret)
	if st != http.StatusOK {
		t.Fatalf("publish: %d %+v", st, res)
	}
	answer := asSDP(t, res["sessionDescription"]).SDP
	const host = `a=candidate:\S+ 1 udp \d+ `
	ip := net.ParseIP(field(t, answer, host+`([\d.]+) \d+ typ host`))
	port, _ := strconv.Atoi(field(t, answer, host+`[\d.]+ (\d+) typ host`))
	return &lateClient{
		t: t, sfu: &net.UDPAddr{IP: ip, Port: port},
		ufrag: field(t, offer.SDP, `a=ice-ufrag:(\S+)`), pwd: field(t, offer.SDP, `a=ice-pwd:(\S+)`),
		theirUfrag: field(t, answer, `a=ice-ufrag:(\S+)`), theirs: field(t, answer, `a=ice-pwd:(\S+)`),
	}
}

func (c *lateClient) path(answers bool) *path {
	c.t.Helper()
	conn, err := net.DialUDP("udp4", &net.UDPAddr{IP: c.sfu.IP}, c.sfu)
	if err != nil {
		c.t.Fatal(err)
	}
	c.t.Cleanup(func() { _ = conn.Close() })
	p := &path{conn: conn, answers: answers}
	go func() {
		buf := make([]byte, 1500)
		for {
			n, err := conn.Read(buf)
			if err != nil {
				return
			}
			if buf[0] == 22 {
				p.hellos.Add(1)
				continue
			}
			m := &stun.Message{Raw: append([]byte(nil), buf[:n]...)}
			if !p.answers || m.Decode() != nil || m.Type != stun.BindingRequest {
				continue
			}
			from := conn.LocalAddr().(*net.UDPAddr)
			if ok, err := stun.Build(m, stun.BindingSuccess, &stun.XORMappedAddress{IP: from.IP, Port: from.Port},
				stun.NewShortTermIntegrity(c.pwd), stun.Fingerprint); err == nil {
				_, _ = conn.Write(ok.Raw)
			}
		}
	}()
	return p
}

// check sends one connectivity check over p. Chrome sends its next one, the first that can nominate,
// 2.5 s after the first answer.
func (c *lateClient) check(p *path, pwd string, nominate bool) {
	c.t.Helper()
	with := []stun.Setter{stun.TransactionID, stun.BindingRequest, stun.NewUsername(c.theirUfrag + ":" + c.ufrag),
		ice.AttrControlling(1), ice.PriorityAttr(1)}
	if nominate {
		with = append(with, ice.UseCandidate())
	}
	m, err := stun.Build(append(with, stun.NewShortTermIntegrity(pwd), stun.Fingerprint)...)
	if err != nil {
		c.t.Fatal(err)
	}
	_, _ = p.conn.Write(m.Raw)
}

// hello waits for the next DTLS hello on p. The SFU repeats an unanswered one after 1 s, then 2 s.
func (p *path) hello(t *testing.T, within time.Duration) {
	t.Helper()
	had := p.hellos.Load()
	for end := time.Now().Add(within); time.Now().Before(end); time.Sleep(10 * time.Millisecond) {
		if p.hellos.Load() > had {
			return
		}
	}
	t.Fatalf("no DTLS hello within %v", within)
}

func TestDTLSStartsOnTheFirstCheckAndFollowsEveryNomination(t *testing.T) {
	c := newLateClient(t)
	// Works in one direction only, and nothing comes from it after the first check.
	dead, wifi, mobile := c.path(false), c.path(true), c.path(true)
	c.check(dead, c.theirs, false)
	dead.hello(t, 500*time.Millisecond)
	c.check(wifi, c.theirs, false)
	c.check(wifi, c.theirs, true)
	wifi.hello(t, 1500*time.Millisecond)
	c.check(mobile, c.theirs, true)
	mobile.hello(t, 2500*time.Millisecond)
	if d, w := dead.hellos.Load(), wifi.hellos.Load(); d != 1 || w != 1 {
		t.Fatalf("still used after the client moved on: first path %d hellos, second %d", d, w)
	}
}

func TestAStrangersCheckIsNotAPath(t *testing.T) {
	c := newLateClient(t)
	stranger, viewer := c.path(true), c.path(true)
	c.check(stranger, "not-the-password-of-this-session", false)
	time.Sleep(200 * time.Millisecond)
	if stranger.hellos.Load() != 0 {
		t.Fatal("took a path that did not authenticate")
	}
	c.check(viewer, c.theirs, false)
	viewer.hello(t, 500*time.Millisecond)
}
