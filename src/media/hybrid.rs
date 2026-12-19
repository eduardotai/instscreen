//! Hybrid delivery: LAN stays direct P2P. Internet uses the Cloudflare Realtime SFU
//! (SFrame E2EE) from the first viewer when the SFU is up and within budget.
//! Direct P2P remains the fallback if the SFU is off, the monthly budget is exhausted,
//! or relay session setup fails. The SFU is never used in the clear.

/// Reserved direct P2P slots for *internet* viewers. 0 = relay from the first remote viewer.
pub const DIRECT_SLOTS: usize = 0;
/// At this many internet viewers, new offers get `{relay:true}` instead of a P2P answer.
pub const SWITCH_ALL_AT: usize = DIRECT_SLOTS + 1;
/// Start publishing to the SFU once this many internet viewers are in (ingress is free).
pub const PREPUBLISH_AT: usize = SWITCH_ALL_AT;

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
    fn internet_relays_from_the_first_viewer_when_sfu_is_up() {
        let p1 = plan(1, true);
        assert_eq!(p1.delivery, Delivery::Relay);
        assert!(p1.publish);
        assert!(p1.switch_new);
        let p3 = plan(3, true);
        assert_eq!(p3.delivery, Delivery::Relay);
        assert!(p3.publish);
        assert!(p3.switch_new);
        assert_eq!(DIRECT_SLOTS, 0);
        assert_eq!(SWITCH_ALL_AT, 1);
        assert_eq!(PREPUBLISH_AT, 1);
        assert!(!plan(0, true).publish);
        assert!(!plan(0, true).switch_new);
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
