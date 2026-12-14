//! Hybrid delivery: direct P2P for the first few viewers, Cloudflare Realtime SFU after that.
//! Media on the SFU path is always SFrame-encrypted (see `e2ee`). The SFU is never used in the
//! clear. If the Worker has no Realtime secret or the monthly budget is exhausted, stay on P2P.

/// Direct P2P slots. The next viewer triggers a switch of *new* internet viewers onto the relay.
pub const DIRECT_SLOTS: usize = 3;
/// At this many internet viewers, new offers get `{relay:true}` instead of a P2P answer.
pub const SWITCH_ALL_AT: usize = DIRECT_SLOTS + 1;
/// Start publishing to the SFU once this many viewers are in (ingress is free).
pub const PREPUBLISH_AT: usize = DIRECT_SLOTS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Direct,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub publish: bool,
    pub switch_new: bool,
    pub delivery: Delivery,
}

/// `n` is the number of internet viewers after this join (1-based for the incoming viewer).
pub fn plan(n: usize, sfu_ok: bool) -> Plan {
    if !sfu_ok {
        return Plan {
            publish: false,
            switch_new: false,
            delivery: Delivery::Direct,
        };
    }
    Plan {
        publish: n >= PREPUBLISH_AT,
        switch_new: n >= SWITCH_ALL_AT,
        delivery: if n >= SWITCH_ALL_AT {
            Delivery::Relay
        } else {
            Delivery::Direct
        },
    }
}

/// A viewer whose ICE failed may use the relay whenever the SFU is up (even with 1 viewer).
pub fn ice_fail_relay(sfu_ok: bool) -> bool {
    sfu_ok
}

/// When the SFU is fanning out, the host uploads once, so the per-viewer upload cap does not apply.
pub fn admission_upload_kbps(upload: u32, sfu_fanout: bool) -> u32 {
    if sfu_fanout { 0 } else { upload }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_three_stay_direct_and_prepublish_at_three() {
        assert_eq!(plan(1, true).delivery, Delivery::Direct);
        assert!(!plan(1, true).publish);
        assert!(!plan(2, true).switch_new);
        let p3 = plan(3, true);
        assert_eq!(p3.delivery, Delivery::Direct);
        assert!(p3.publish);
        assert!(!p3.switch_new);
        let p4 = plan(4, true);
        assert_eq!(p4.delivery, Delivery::Relay);
        assert!(p4.publish);
        assert!(p4.switch_new);
    }

    #[test]
    fn sfu_off_never_relays() {
        let p = plan(10, false);
        assert_eq!(p.delivery, Delivery::Direct);
        assert!(!p.publish);
        assert!(!p.switch_new);
        assert!(!ice_fail_relay(false));
        assert!(ice_fail_relay(true));
    }

    #[test]
    fn fanout_drops_the_per_viewer_upload_cap() {
        assert_eq!(admission_upload_kbps(8000, false), 8000);
        assert_eq!(admission_upload_kbps(8000, true), 0);
    }
}
