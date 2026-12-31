package sfu

import (
	"context"
	"fmt"
	"strings"
	"sync"
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/webrtc/v4"
)

// Session is one Cloudflare Realtime session: one PeerConnection.
type Session struct {
	ID string

	engine *Engine
	pc     *webrtc.PeerConnection
	ctx    context.Context
	cancel context.CancelFunc

	mu sync.Mutex
	// localByMid: mid → published trackName on this session
	localByMid map[string]string
	// remoteByMid: mid → {publisher session, trackName}
	remoteByMid map[string]remoteRef
	created     time.Time
	idleTimer   *time.Timer
	ttlTimer    *time.Timer
	connTimer   *time.Timer
	tornDown    bool
	// publishers this session pulls media from
	sources map[string]struct{}
}

type remoteRef struct {
	sessionID string
	trackName string
}

func newSession(e *Engine, id string, pc *webrtc.PeerConnection) *Session {
	ctx, cancel := context.WithCancel(context.Background())
	s := &Session{
		ID:          id,
		engine:      e,
		pc:          pc,
		ctx:         ctx,
		cancel:      cancel,
		localByMid:  make(map[string]string),
		remoteByMid: make(map[string]remoteRef),
		created:     time.Now(),
		sources:     make(map[string]struct{}),
	}
	if e.cfg.ConnectTimeout > 0 {
		s.connTimer = time.AfterFunc(e.cfg.ConnectTimeout, func() {
			e.log.Info("session never connected", "session", id)
			e.dropSession(id)
		})
	}
	pc.OnConnectionStateChange(func(st webrtc.PeerConnectionState) {
		e.log.Info("ice state", "session", id, "state", st.String())
		switch st {
		case webrtc.PeerConnectionStateFailed, webrtc.PeerConnectionStateClosed:
			e.dropSession(id)
		case webrtc.PeerConnectionStateDisconnected:
			s.armIdle()
		case webrtc.PeerConnectionStateConnected:
			s.clearIdle()
			if s.connTimer != nil {
				s.connTimer.Stop()
			}
			// Only now can a new viewer receive the keyframe it needs to start.
			s.requestKeyframes()
		}
	})
	pc.OnTrack(func(remote *webrtc.TrackRemote, receiver *webrtc.RTPReceiver) {
		s.onTrack(remote, receiver)
	})
	if e.cfg.SessionTTL > 0 {
		s.ttlTimer = time.AfterFunc(e.cfg.SessionTTL, func() {
			e.log.Info("session ttl", "session", id)
			e.dropSession(id)
		})
	}
	return s
}

func (s *Session) armIdle() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.tornDown {
		return
	}
	if s.idleTimer != nil {
		s.idleTimer.Stop()
	}
	d := s.engine.cfg.IdleTimeout
	if d <= 0 {
		d = time.Minute
	}
	id := s.ID
	eng := s.engine
	s.idleTimer = time.AfterFunc(d, func() {
		eng.log.Info("session idle", "session", id)
		eng.dropSession(id)
	})
}

func (s *Session) clearIdle() {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.idleTimer != nil {
		s.idleTimer.Stop()
		s.idleTimer = nil
	}
}

func (s *Session) onTrack(remote *webrtc.TrackRemote, receiver *webrtc.RTPReceiver) {
	mid := transceiverMid(s.pc, receiver)
	s.mu.Lock()
	name := s.localByMid[mid]
	s.mu.Unlock()
	if name == "" {
		name = remote.ID()
		if name == "" {
			name = "video"
		}
		s.engine.log.Info("ontrack without mid map", "session", s.ID, "mid", mid, "name", name)
	}
	pub := s.engine.publication(s.ID, name)
	if pub == nil {
		kind := webrtc.RTPCodecTypeVideo
		if remote.Kind() == webrtc.RTPCodecTypeAudio {
			kind = webrtc.RTPCodecTypeAudio
		}
		pub = newPublication(s.ID, name, kind)
		s.engine.registerPub(pub)
	}
	if err := pub.attachRemote(s.pc, remote); err != nil {
		s.engine.log.Error("attach remote track", "err", err)
		return
	}
	s.engine.log.Info("publisher track", "session", s.ID, "track", name, "mid", mid, "codec", remote.Codec().MimeType)
	go s.readPublisherRTP(pub, remote)
}

func (s *Session) readPublisherRTP(pub *Publication, remote *webrtc.TrackRemote) {
	buf := make([]byte, 1600)
	watchLoss := s.engine.playout != nil && remote.Kind() == webrtc.RTPCodecTypeVideo
	for {
		if s.ctx.Err() != nil {
			return
		}
		n, _, err := remote.Read(buf)
		if err != nil {
			return
		}
		if watchLoss {
			pub.loss.observe(buf[:n], time.Now)
		}
		// TrackLocalStaticRTP.Write unmarshals synchronously, and pion's NACK responder
		// (PacketFactoryCopy) and SRTP writers copy before Write returns, so buf[:n] can
		// be reused without a per-packet heap allocation.
		if err := pub.forwardRTP(buf[:n]); err != nil {
			return
		}
	}
}

// AddTracks implements POST /tracks/new.
func (s *Session) AddTracks(req TracksRequest) (TracksResponse, error) {
	if len(req.Tracks) == 0 && !req.AutoDiscover {
		return TracksResponse{
			ErrorCode:        "invalid_request",
			ErrorDescription: "tracks required",
			Error:            "tracks required",
		}, nil
	}
	loc := ""
	for _, t := range req.Tracks {
		l := strings.ToLower(t.Location)
		if l == "" {
			l = "local"
		}
		if loc == "" {
			loc = l
		} else if loc != l {
			return TracksResponse{
				ErrorCode:        "invalid_request",
				ErrorDescription: "all tracks in one request must be local or all remote",
				Error:            "mixed track locations",
			}, nil
		}
	}
	if loc == "remote" {
		return s.addRemote(req.Tracks)
	}
	return s.addLocal(req)
}

func (s *Session) addLocal(req TracksRequest) (TracksResponse, error) {
	if req.SessionDescription == nil || req.SessionDescription.SDP == "" {
		return TracksResponse{
			ErrorCode:        "invalid_request",
			ErrorDescription: "sessionDescription (offer) required for local tracks",
			Error:            "sessionDescription (offer) required",
		}, nil
	}
	if req.SessionDescription.Type != "" && req.SessionDescription.Type != "offer" {
		return TracksResponse{
			ErrorCode:        "invalid_request",
			ErrorDescription: "local tracks require an offer",
			Error:            "local tracks require an offer",
		}, nil
	}

	type localReg struct {
		name string
		kind webrtc.RTPCodecType
	}
	regs := make([]localReg, 0, len(req.Tracks))
	s.mu.Lock()
	for _, t := range req.Tracks {
		name := t.TrackName
		if name == "" {
			name = "video"
		}
		if t.Mid != "" {
			s.localByMid[t.Mid] = name
		}
		regs = append(regs, localReg{name, inferKind(name, t.Kind, 0)})
	}
	s.mu.Unlock()
	for _, r := range regs {
		if s.engine.publication(s.ID, r.name) == nil {
			s.engine.registerPub(newPublication(s.ID, r.name, r.kind))
		}
	}

	if err := s.pc.SetRemoteDescription(pionSDP(*req.SessionDescription)); err != nil {
		return TracksResponse{
			ErrorCode:        "sdp_error",
			ErrorDescription: err.Error(),
			Error:            err.Error(),
		}, nil
	}
	answer, err := s.pc.CreateAnswer(nil)
	if err != nil {
		return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error()}, nil
	}
	local, err := s.setLocalAndGather(answer)
	if err != nil {
		return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error()}, nil
	}

	out := make([]TrackObject, 0, len(req.Tracks))
	for _, t := range req.Tracks {
		name := t.TrackName
		if name == "" {
			name = "video"
		}
		out = append(out, TrackObject{
			Location:  "local",
			Mid:       t.Mid,
			TrackName: name,
		})
	}
	return TracksResponse{
		RequiresImmediateRenegotiation: false,
		SessionDescription:             apiSDP(local),
		Tracks:                         out,
	}, nil
}

func (s *Session) addRemote(tracks []TrackObject) (TracksResponse, error) {
	out := make([]TrackObject, 0, len(tracks))
	var added int
	for _, t := range tracks {
		item := TrackObject{
			Location:  "remote",
			SessionID: t.SessionID,
			TrackName: t.TrackName,
		}
		if t.SessionID == "" || t.TrackName == "" {
			item.ErrorCode = "invalid_request"
			item.ErrorDescription = "remote tracks need sessionId and trackName"
			out = append(out, item)
			continue
		}
		pub := s.engine.publication(t.SessionID, t.TrackName)
		if pub == nil {
			item.ErrorCode = "not_found_track_error"
			item.ErrorDescription = "track not found"
			out = append(out, item)
			continue
		}
		// Register source before attaching so a concurrent dropSession(t.SessionID) never misses
		// this subscriber during its orphan scan.
		s.mu.Lock()
		_, hadSource := s.sources[t.SessionID]
		s.sources[t.SessionID] = struct{}{}
		s.mu.Unlock()
		rollbackSource := func() {
			if !hadSource {
				s.mu.Lock()
				delete(s.sources, t.SessionID)
				s.mu.Unlock()
			}
		}
		local, err := pub.localTrack()
		if err != nil {
			rollbackSource()
			item.ErrorCode = "internal_error"
			item.ErrorDescription = err.Error()
			out = append(out, item)
			continue
		}
		sender, err := s.pc.AddTrack(local)
		if err != nil {
			rollbackSource()
			item.ErrorCode = "internal_error"
			item.ErrorDescription = err.Error()
			out = append(out, item)
			continue
		}
		if s.engine.publication(t.SessionID, t.TrackName) != pub || pub.closed.Load() {
			_ = s.pc.RemoveTrack(sender)
			rollbackSource()
			item.ErrorCode = "not_found_track_error"
			item.ErrorDescription = "track closed"
			out = append(out, item)
			continue
		}
		var linked uint32
		if hub := s.engine.playout; hub != nil && local.Kind() == webrtc.RTPCodecTypeVideo {
			if enc := sender.GetParameters().Encodings; len(enc) > 0 {
				linked = uint32(enc[0].SSRC)
				hub.link(linked, &pub.loss)
			}
		}
		go func() {
			s.readSubscriberRTCP(pub, sender)
			if linked != 0 {
				s.engine.playout.unlink(linked)
			}
		}()
		pub.requestKeyframe()
		added++
		out = append(out, item)
		s.engine.log.Info("subscribe", "session", s.ID, "from", t.SessionID, "track", t.TrackName)
	}

	if added == 0 {
		return TracksResponse{
			RequiresImmediateRenegotiation: false,
			Tracks:                         out,
			ErrorCode:                      "not_found_track_error",
			ErrorDescription:               "no tracks added",
			Error:                          "no tracks added",
		}, nil
	}

	offer, err := s.pc.CreateOffer(nil)
	if err != nil {
		return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error(), Tracks: out}, nil
	}
	local, err := s.setLocalAndGather(offer)
	if err != nil {
		return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error(), Tracks: out}, nil
	}

	for i := range out {
		if out[i].ErrorCode != "" {
			continue
		}
		mid := midForSender(s.pc, out[i].TrackName, i)
		out[i].Mid = mid
		s.mu.Lock()
		s.remoteByMid[mid] = remoteRef{out[i].SessionID, out[i].TrackName}
		s.mu.Unlock()
	}

	return TracksResponse{
		RequiresImmediateRenegotiation: true,
		SessionDescription:             apiSDP(local),
		Tracks:                         out,
	}, nil
}

func (s *Session) requestKeyframes() {
	s.mu.Lock()
	refs := make([]remoteRef, 0, len(s.remoteByMid))
	for _, r := range s.remoteByMid {
		refs = append(refs, r)
	}
	s.mu.Unlock()
	for _, r := range refs {
		if pub := s.engine.publication(r.sessionID, r.trackName); pub != nil {
			pub.requestKeyframe()
		}
	}
}

func (s *Session) readSubscriberRTCP(pub *Publication, sender *webrtc.RTPSender) {
	buf := make([]byte, 1500)
	for {
		if s.ctx.Err() != nil {
			return
		}
		n, _, err := sender.Read(buf)
		if err != nil {
			return
		}
		pkts, err := rtcp.Unmarshal(buf[:n])
		if err != nil {
			continue
		}
		for _, pkt := range pkts {
			switch pkt.(type) {
			case *rtcp.PictureLossIndication, *rtcp.FullIntraRequest:
				pub.requestKeyframeThrottled()
			}
		}
	}
}

// Renegotiate implements PUT /renegotiate.
func (s *Session) Renegotiate(sd SessionDescription) (TracksResponse, error) {
	if sd.SDP == "" {
		return TracksResponse{
			ErrorCode: "invalid_request", ErrorDescription: "sessionDescription required", Error: "sessionDescription required",
		}, nil
	}
	desc := pionSDP(sd)
	if err := s.pc.SetRemoteDescription(desc); err != nil {
		return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error()}, nil
	}
	if desc.Type == webrtc.SDPTypeOffer {
		answer, err := s.pc.CreateAnswer(nil)
		if err != nil {
			return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error()}, nil
		}
		local, err := s.setLocalAndGather(answer)
		if err != nil {
			return TracksResponse{ErrorCode: "sdp_error", ErrorDescription: err.Error(), Error: err.Error()}, nil
		}
		return TracksResponse{SessionDescription: apiSDP(local)}, nil
	}
	return TracksResponse{}, nil
}

// CloseTracks implements PUT /tracks/close.
func (s *Session) CloseTracks(req CloseTracksRequest) (TracksResponse, error) {
	out := make([]TrackObject, 0, len(req.Tracks))
	for _, t := range req.Tracks {
		item := TrackObject{Mid: t.Mid}
		s.mu.Lock()
		name, isLocal := s.localByMid[t.Mid]
		_, isRemote := s.remoteByMid[t.Mid]
		if isLocal {
			delete(s.localByMid, t.Mid)
		}
		if isRemote {
			delete(s.remoteByMid, t.Mid)
		}
		s.mu.Unlock()
		if isLocal {
			s.engine.unregisterPub(s.ID, name)
			out = append(out, item)
			continue
		}
		if isRemote {
			for _, tr := range s.pc.GetTransceivers() {
				if tr.Mid() == t.Mid {
					_ = tr.Stop()
				}
			}
			out = append(out, item)
			continue
		}
		item.ErrorCode = "close_track_error"
		item.ErrorDescription = "Track doesn't exist or was already closed"
		out = append(out, item)
	}

	resp := TracksResponse{Tracks: out, RequiresImmediateRenegotiation: false}
	if req.Force || req.SessionDescription == nil {
		return resp, nil
	}
	if err := s.pc.SetRemoteDescription(pionSDP(*req.SessionDescription)); err != nil {
		resp.ErrorCode = "sdp_error"
		resp.ErrorDescription = err.Error()
		resp.Error = err.Error()
		return resp, nil
	}
	if req.SessionDescription.Type == "offer" {
		answer, err := s.pc.CreateAnswer(nil)
		if err != nil {
			resp.ErrorCode = "sdp_error"
			resp.ErrorDescription = err.Error()
			resp.Error = err.Error()
			return resp, nil
		}
		local, err := s.setLocalAndGather(answer)
		if err != nil {
			resp.ErrorCode = "sdp_error"
			resp.ErrorDescription = err.Error()
			resp.Error = err.Error()
			return resp, nil
		}
		resp.SessionDescription = apiSDP(local)
	}
	return resp, nil
}

// State implements GET /sessions/{id}.
func (s *Session) State() SessionState {
	st := SessionState{ConnectionState: s.pc.ConnectionState().String(), EgressBytes: s.egressBytes()}
	s.mu.Lock()
	locals := make([][2]string, 0, len(s.localByMid))
	for mid, name := range s.localByMid {
		locals = append(locals, [2]string{mid, name})
	}
	remotes := make([]TrackObject, 0, len(s.remoteByMid))
	for mid, ref := range s.remoteByMid {
		remotes = append(remotes, TrackObject{
			Location:  "remote",
			Mid:       mid,
			SessionID: ref.sessionID,
			TrackName: ref.trackName,
			Status:    "active",
		})
	}
	s.mu.Unlock()
	for _, pair := range locals {
		mid, name := pair[0], pair[1]
		status := "inactive"
		if p := s.engine.publication(s.ID, name); p != nil {
			if p.isLive() {
				status = "active"
			}
			st.BytesReceived += p.bytesIn.Load()
			st.BytesSent += p.bytesOut.Load()
		}
		st.Tracks = append(st.Tracks, TrackObject{
			Location:  "local",
			Mid:       mid,
			TrackName: name,
			Status:    status,
		})
	}
	st.Tracks = append(st.Tracks, remotes...)
	return st
}

func (s *Session) setLocalAndGather(desc webrtc.SessionDescription) (*webrtc.SessionDescription, error) {
	done := webrtc.GatheringCompletePromise(s.pc)
	if err := s.pc.SetLocalDescription(desc); err != nil {
		return nil, err
	}
	select {
	case <-done:
	case <-s.ctx.Done():
		return nil, fmt.Errorf("session closed")
	case <-time.After(s.engine.cfg.GatherTimeout):
		s.engine.log.Warn("ice gather timeout", "session", s.ID)
	}
	ld := s.pc.LocalDescription()
	if ld == nil {
		return nil, fmt.Errorf("no local description")
	}
	return ld, nil
}

func (s *Session) teardown() {
	s.mu.Lock()
	if s.tornDown {
		s.mu.Unlock()
		return
	}
	s.tornDown = true
	if s.idleTimer != nil {
		s.idleTimer.Stop()
	}
	if s.ttlTimer != nil {
		s.ttlTimer.Stop()
	}
	s.mu.Unlock()
	if s.connTimer != nil {
		s.connTimer.Stop()
	}
	s.cancel()
	s.engine.unregisterPubs(s.ID)
	s.engine.recordFinal(s.ID, s.egressBytes())
	_ = s.pc.Close()
	s.engine.log.Info("session closed", "session", s.ID)
}

func (s *Session) subscribedTo(publisher string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, ok := s.sources[publisher]
	return ok
}

// egressBytes is what the ICE transport sent to this peer.
func (s *Session) egressBytes() uint64 {
	for _, st := range s.pc.GetStats() {
		if t, ok := st.(webrtc.TransportStats); ok {
			return t.BytesSent
		}
	}
	return 0
}

func transceiverMid(pc *webrtc.PeerConnection, receiver *webrtc.RTPReceiver) string {
	for _, t := range pc.GetTransceivers() {
		if t.Receiver() == receiver {
			return t.Mid()
		}
	}
	return ""
}

func midForSender(pc *webrtc.PeerConnection, trackName string, fallbackIndex int) string {
	for _, t := range pc.GetTransceivers() {
		snd := t.Sender()
		if snd == nil || snd.Track() == nil {
			continue
		}
		if snd.Track().ID() == trackName {
			if m := t.Mid(); m != "" {
				return m
			}
		}
	}
	trs := pc.GetTransceivers()
	if fallbackIndex >= 0 && fallbackIndex < len(trs) {
		return trs[fallbackIndex].Mid()
	}
	return fmt.Sprintf("%d", fallbackIndex)
}
