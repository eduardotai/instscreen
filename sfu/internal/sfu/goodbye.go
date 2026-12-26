package sfu

import (
	"net"
	"sync"
	"time"

	"github.com/pion/transport/v3"
)

// goodbyeAgain are the pauses before a goodbye is said again, and then once more: far enough apart to
// outlive a short burst of loss.
var goodbyeAgain = [...]time.Duration{30 * time.Millisecond, 90 * time.Millisecond}

// goodbyeNet gives pion sockets that repeat the DTLS goodbye. It is one packet, sent once: a viewer who
// loses it stays on a frozen picture until it has been silent for seconds.
type goodbyeNet struct{ transport.Net }

func (n goodbyeNet) ListenUDP(network string, addr *net.UDPAddr) (transport.UDPConn, error) {
	c, err := n.Net.ListenUDP(network, addr)
	if err != nil {
		return nil, err
	}
	return &goodbyeConn{UDPConn: c}, nil
}

type goodbyeConn struct {
	transport.UDPConn
	mu    sync.Mutex
	alert []byte
	to    net.Addr
}

func (c *goodbyeConn) WriteTo(b []byte, to net.Addr) (int, error) {
	if len(b) > 0 && b[0] == 21 { // DTLS alert
		c.mu.Lock()
		c.alert, c.to = append([]byte(nil), b...), to
		c.mu.Unlock()
	}
	return c.UDPConn.WriteTo(b, to)
}

// Close returns at once. The socket goes away after the last copy, so no new session gets its port
// before that. The bytes are the same: whoever has them already ignores the copies.
func (c *goodbyeConn) Close() error {
	c.mu.Lock()
	alert, to := c.alert, c.to
	c.alert = nil
	c.mu.Unlock()
	if alert == nil {
		return c.UDPConn.Close()
	}
	// pion waits for its read loop to end, and its own deadline covers writes too.
	_ = c.SetReadDeadline(time.Now())
	_ = c.SetWriteDeadline(time.Time{})
	go func() {
		for _, pause := range goodbyeAgain {
			time.Sleep(pause)
			_, _ = c.UDPConn.WriteTo(alert, to)
		}
		_ = c.UDPConn.Close()
	}()
	return nil
}
