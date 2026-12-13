//! Property tests for preview/SSRF, self-updater, config parsing/migration, CLI validation,
//! and desktop UI state machines (stop-share, mute/deafen, paste tracker, auto-fetch, links, redact).

use proptest::prelude::*;
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::app::{
    is_server_link, split_upload_shares, stop_share_transition,
    widgets::{dialog_bounds, local_time, redact, split_links},
};
use crate::config::AppConfig;
use crate::http::{is_public_ip, join, split_url};
use crate::pipeline::Preset;
use crate::relay::DEFAULT_VIEWER_URL;
use crate::update::{MAX_EXE, allowed_github_host, newer, parse_version};
use crate::validate_preset;

proptest! {
    // -------------------------------------------------------------------------
    // Commit 73fa3d2: preview::is_public_ip SSRF guard (IPv4, IPv6, IPv4-mapped parity)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_preview_ssrf_is_public_ip_blocks_non_public_and_v4_mapped_matches(
        a in any::<u8>(),
        b in any::<u8>(),
        c in any::<u8>(),
        d in any::<u8>(),
        v6_segs in any::<[u16; 8]>(),
    ) {
        let v4 = Ipv4Addr::new(a, b, c, d);
        let pub_v4 = is_public_ip(IpAddr::V4(v4));
        // IPv4-mapped IPv6 MUST match IPv4 SSRF verdict identically!
        prop_assert_eq!(is_public_ip(IpAddr::V6(v4.to_ipv6_mapped())), pub_v4);

        let must_block = a == 0
            || a == 10
            || a == 127
            || (a == 100 && (64..128).contains(&b))
            || (a == 169 && b == 254)
            || (a == 172 && (16..32).contains(&b))
            || (a == 192 && b == 0 && c == 0)
            || (a == 192 && b == 0 && c == 2)
            || (a == 192 && b == 168)
            || (a == 198 && (b == 18 || b == 19))
            || (a == 198 && b == 51 && c == 100)
            || (a == 203 && b == 0 && c == 113)
            || a >= 224;
        if must_block {
            prop_assert!(!pub_v4, "SSRF leak for {v4}");
        }

        let v6 = Ipv6Addr::from(v6_segs);
        if v6.to_ipv4_mapped().is_none() {
            let expected = (v6_segs[0] & 0xe000) == 0x2000
                && !(v6_segs[0] == 0x2001 && v6_segs[1] == 0x0db8);
            prop_assert_eq!(is_public_ip(IpAddr::V6(v6)), expected);
        }
    }

    // -------------------------------------------------------------------------
    // Commits 3b3106e, 73fa3d2: preview::split_url & join (userinfo, IPv6, CRLF injection)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_preview_split_url_fuzz_and_userinfo_ipv6_crlf(
        raw in "\\PC{0,120}",
        user in "[a-z0-9]{1,8}",
        pass in "[a-z0-9]{1,8}",
        host in "[a-z0-9-]{1,12}\\.[a-z]{2,6}",
        port in 1u16..=65535,
        path in "/[a-zA-Z0-9._~/-]{0,30}",
    ) {
        if let Some((_, h, _, p)) = split_url(&raw) {
            prop_assert!(!h.is_empty());
            prop_assert!(!h.contains('@'));
            prop_assert!(p.starts_with('/'));
            prop_assert!(!p.chars().any(|c| c.is_control() || c.is_whitespace()));
            prop_assert!(!p.contains('#'));
        }

        // user:pass@ before host must not fool :port parser.
        let with_auth = format!("https://{user}:{pass}@{host}{path}");
        let plain = format!("https://{host}{path}");
        prop_assert_eq!(split_url(&with_auth), split_url(&plain));

        // CRLF in path must be rejected (HTTP header injection / request splitting).
        let smuggle = format!("https://{host}/ok\r\nX-Evil: 1");
        prop_assert!(split_url(&smuggle).is_none());

        // Bracketed IPv6 with explicit port parses cleanly.
        let v6_url = format!("https://[2001:4860:4860::8888]:{port}{path}");
        prop_assert_eq!(
            split_url(&v6_url),
            Some((true, "[2001:4860:4860::8888]".into(), port, path.clone()))
        );

        // join resolves root-relative and protocol-relative links cleanly.
        let joined = join(&plain, "/img.png").unwrap();
        prop_assert_eq!(joined, format!("https://{host}/img.png"));
    }


    #[test]
    fn prop_update_host_allowlist_version_and_mandatory_sha256(
        a in 0u32..50,
        b in 0u32..50,
        c in 0u32..50,
        cur_a in 0u32..50,
        cur_b in 0u32..50,
        cur_c in 0u32..50,
        size in 0usize..=(MAX_EXE + 1024),
        sub in "[a-z0-9-]{1,12}",
        evil_prefix in "[a-z]{1,8}",
        hex_digest in "[0-9a-fA-F]{64}",
    ) {
        prop_assert_eq!(parse_version(&format!("v{a}.{b}.{c}")), Some((a, b, c)));
        prop_assert_eq!(parse_version(&format!("{a}.{b}.{c}")), Some((a, b, c)));

        // Host allowlist accepts githubusercontent subdomains, rejects spoofing!
        let ok_host = format!("{sub}.githubusercontent.com");
        let bad_host1 = format!("{evil_prefix}github.com");
        let bad_host2 = format!("githubusercontent.com.{evil_prefix}.com");
        prop_assert!(allowed_github_host(&ok_host));
        prop_assert!(!allowed_github_host(&bad_host1));
        prop_assert!(!allowed_github_host(&bad_host2));
        prop_assert!(!allowed_github_host(""));

        let cur = format!("{cur_a}.{cur_b}.{cur_c}");
        let valid_url = format!("https://github.com/eduardotai/instscreen/releases/download/v{a}.{b}.{c}/instscreen.exe");
        let rel_json = json!({
            "tag_name": format!("v{a}.{b}.{c}"),
            "assets": [{
                "name": "instscreen.exe",
                "browser_download_url": valid_url,
                "size": size,
                "digest": format!("sha256:{hex_digest}"),
            }]
        });
        let expected_ok = (a, b, c) > (cur_a, cur_b, cur_c) && size > 0 && size <= MAX_EXE;
        prop_assert_eq!(newer(&rel_json, &cur).is_some(), expected_ok);

        // Missing or non-hex digest must ALWAYS be rejected (73fa3d2).
        let no_digest = json!({
            "tag_name": "v99.0.0",
            "assets": [{
                "name": "instscreen.exe",
                "browser_download_url": "https://github.com/eduardotai/instscreen/releases/download/v99.0.0/instscreen.exe",
                "size": 1024,
            }]
        });
        prop_assert!(newer(&no_digest, &cur).is_none());

        // Spoofed repo URL must ALWAYS be rejected (aef69b4).
        let wrong_repo = json!({
            "tag_name": "v99.0.0",
            "assets": [{
                "name": "instscreen.exe",
                "browser_download_url": "https://github.com/attacker/instscreen/releases/download/v99.0.0/instscreen.exe",
                "size": 1024,
                "digest": format!("sha256:{hex_digest}"),
            }]
        });
        prop_assert!(newer(&wrong_repo, &cur).is_none());
    }

    // -------------------------------------------------------------------------
    // Commits 40a002a, 73fa3d2, 33404fc, f3fed88: AppConfig BOM invariance, NaN/Inf/range clamping,
    // legacy GitHub Pages migration idempotence, and corrupt JSON no-panic
    // -------------------------------------------------------------------------
    #[test]
    fn prop_config_parse_bom_clamping_and_legacy_migration(
        boms in 0usize..=4,
        preset in any::<usize>(),
        max_viewers in 0usize..100,
        stream_volume in -10.0f64..10.0,
        upload_mbps in -100.0f64..50_000.0,
        http_port in any::<u16>(),
        custom_kbps in any::<u32>(),
        replay_secs in 0u32..500,
        auth in "[a-zA-Z0-9]{16,32}",
        raw_fuzz in "\\PC{0,120}",
    ) {
        let _ = AppConfig::parse(&raw_fuzz);

        let j = json!({
            "preset": preset,
            "max_viewers": max_viewers,
            "stream_volume": stream_volume,
            "upload_mbps": upload_mbps,
            "http_port": http_port,
            "custom_kbps": custom_kbps,
            "replay_secs": replay_secs,
            "auth": auth,
            "voice_code": "gone",
            "brokers": ["", "   "],
        })
        .to_string();

        let with_bom = format!("{}{j}", "\u{feff}".repeat(boms));
        let c = AppConfig::parse(&with_bom).expect("valid json with BOM");
        let c_plain = AppConfig::parse(&j).expect("valid json");
        prop_assert_eq!(c.preset, c_plain.preset);
        prop_assert!(c.preset < Preset::ALL.len());
        prop_assert!((1..=10).contains(&c.max_viewers));
        prop_assert!(c.stream_volume.is_finite() && (0.0..=1.0).contains(&c.stream_volume));
        prop_assert!(c.upload_mbps.is_finite() && (0.0..=10_000.0).contains(&c.upload_mbps));
        prop_assert!((1024..=65520).contains(&c.http_port));
        prop_assert!(c.custom_kbps <= 50_000);
        prop_assert!(c.replay_secs <= 120);
        prop_assert!(!c.brokers.is_empty());
        prop_assert!(c.brokers.iter().all(|b| !b.trim().is_empty()));
        let dumped = serde_json::to_string(&c).unwrap();
        prop_assert!(!dumped.contains("\"auth\""));
        prop_assert!(!dumped.contains("voice_code"));
    }

    #[test]
    fn prop_config_legacy_viewer_url_migration_idempotent_and_preserves_custom(
        scheme in prop_oneof![Just("https://"), Just("http://"), Just("HTTPS://")],
        slashes in 0usize..=4,
        custom in prop_oneof![
            Just("".to_string()),
            Just("https://my.viewer.example/".to_string()),
            Just("https://eduardotai.github.io/instscreen/extra".to_string()),
        ],
    ) {
        let legacy = format!(" {scheme}eduardotai.github.io/instscreen{} ", "/".repeat(slashes));
        let j_legacy = json!({ "viewer_url": legacy }).to_string();
        let (c1, migrated1) = AppConfig::parse_with_migration(&j_legacy).unwrap();
        prop_assert!(migrated1);
        prop_assert_eq!(&c1.viewer_url, DEFAULT_VIEWER_URL);
        // Second parse is idempotent (migrated == false).
        let (c2, migrated2) = AppConfig::parse_with_migration(&serde_json::to_string(&c1).unwrap()).unwrap();
        prop_assert!(!migrated2);
        prop_assert_eq!(c2.viewer_url, DEFAULT_VIEWER_URL);

        // Custom or empty viewer_url is NEVER overwritten!
        let j_custom = json!({ "viewer_url": custom }).to_string();
        let (c3, migrated3) = AppConfig::parse_with_migration(&j_custom).unwrap();
        prop_assert!(!migrated3);
        prop_assert_eq!(c3.viewer_url, custom);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: CLI validate_preset enforces height/fps/kbps bounds
    // -------------------------------------------------------------------------
    #[test]
    fn prop_cli_validate_preset_bounds(
        height in 0u32..=6000,
        fps in 0u32..=360,
        kbps in 0u32..=60_000,
    ) {
        let ok = (144..=4320).contains(&height)
            && (1..=240).contains(&fps)
            && (200..=50_000).contains(&kbps);
        prop_assert_eq!(validate_preset(height, fps, kbps).is_ok(), ok);
    }

    // -------------------------------------------------------------------------
    // Commits 43cac57, 58717cd: stop_share_transition never panics, preserves focus & stage_mine IDs
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_stop_share_transition_preserves_focus(
        len in 0usize..=10,
        raw_cur in 0usize..=10,
        i in 0usize..=12,
    ) {
        let cur = if len == 0 { 0 } else { raw_cur % len };
        let got = stop_share_transition(len, cur, i);

        if i >= len {
            prop_assert_eq!(got, None);
        } else {
            let (next_cur, clear_hist) = got.expect("in bounds");
            let mut ids: Vec<usize> = (0..len).collect();
            let focused_id = ids[cur];
            ids.remove(i);

            if ids.is_empty() {
                prop_assert_eq!(next_cur, 0);
                prop_assert!(clear_hist);
            } else {
                prop_assert!(next_cur < ids.len());
                if i != cur {
                    prop_assert_eq!(ids[next_cur], focused_id);
                    prop_assert!(!clear_hist);
                } else {
                    prop_assert!(clear_hist);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: Weighted multi-share upload split monotonicity & total budget bound
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_split_upload_shares_monotonic_and_bounded(
        total in any::<u32>(),
        counts in prop::collection::vec(0u32..50, 0..10),
    ) {
        let shares = split_upload_shares(total, &counts);
        prop_assert_eq!(shares.len(), counts.len());
        if total == 0 {
            prop_assert!(shares.iter().all(|&s| s == 0));
        } else if counts.len() == 1 {
            prop_assert_eq!(shares[0], total);
        } else if counts.len() > 1 {
            let active_sum: u64 = counts
                .iter()
                .zip(&shares)
                .filter(|&(&c, _)| c > 0)
                .map(|(_, &s)| s as u64)
                .sum();
            prop_assert!(active_sum <= total as u64);
            for i in 0..counts.len() {
                for j in 0..counts.len() {
                    if counts[i] > 0 && counts[j] > 0 && counts[i] >= counts[j] {
                        prop_assert!(shares[i] >= shares[j]);
                    }
                }
            }
        }
    }


    #[test]
    fn prop_app_dialog_bounds_never_overflow_viewport(
        req_w in 100.0f32..2000.0,
        sw in 780.0f32..3840.0,
        sh in 560.0f32..2160.0,
    ) {
        let (w, h) = dialog_bounds(req_w, sw, sh);
        prop_assert!(w > 0.0 && w <= req_w && w <= sw - 80.0);
        prop_assert!(h > 0.0 && h <= sh - 140.0);
    }

    // -------------------------------------------------------------------------
    // Commit b6fa407: redact strips room access token and is idempotent
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_redact_never_leaks_token_and_is_idempotent(
        room in "[a-z0-9]{4,12}",
        token in "[a-zA-Z0-9_-]{8,24}",
        extra in "[a-zA-Z0-9=&_-]{0,16}",
    ) {
        let link = format!("https://instscreen.com.br/#s={room}&t={token}{extra}");
        let r = redact(&link);
        prop_assert!(!r.contains(&token));
        prop_assert!(r.ends_with("t=…"));
        prop_assert_eq!(redact(&r), r);

        let no_tok = format!("https://instscreen.com.br/#s={room}");
        prop_assert_eq!(redact(&no_tok), no_tok);
    }

    // -------------------------------------------------------------------------
    // Commit 66995b6: split_links lossless partition & strict http(s) scheme allowlist
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_split_links_lossless_and_only_http_schemes(
        text in "\\PC{0,160}",
        evil in prop_oneof!["file:///C:/Windows/win.ini", "javascript:alert(1)", "ms-settings:display", "data:text/html,hi"],
    ) {
        let combined = format!("{text} {evil} https://example.com/a,");
        let pieces = split_links(&combined);
        let rejoined: String = pieces.iter().map(|(_, s)| *s).collect();
        prop_assert_eq!(&rejoined, &combined);

        for (is_link, piece) in pieces {
            if is_link {
                prop_assert!(piece.starts_with("http://") || piece.starts_with("https://"));
                prop_assert!(!piece.chars().any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '"')));
                prop_assert!(!piece.ends_with(['.', ',', ';', ':', '!', '?', ')', ']', '\'']));
                let (_, host) = piece.split_once("://").unwrap();
                prop_assert!(!host.is_empty());
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: local_time never overflows/panics for any u64 unix timestamp
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_local_time_never_panics_on_any_u64(unix in any::<u64>()) {
        let _ = local_time(unix);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: is_server_link case-insensitivity
    // -------------------------------------------------------------------------
    #[test]
    fn prop_app_is_server_link_case_insensitive(
        host in "[a-z0-9.-]{3,20}",
        mixed_srv in prop_oneof![Just("servidor.html#"), Just("SERVIDOR.HTML#"), Just("Servidor.Html#")],
        frag in "[a-z0-9=&_-]{1,20}",
    ) {
        let srv_url = format!("https://{host}/{mixed_srv}{frag}");
        let idx_url = format!("https://{host}/index.html#{frag}");
        prop_assert!(is_server_link(&srv_url));
        prop_assert!(!is_server_link(&idx_url));
    }
}
