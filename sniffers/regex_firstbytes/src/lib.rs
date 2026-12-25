//! `wayhouse` sniffer: a bounded, **runtime-configured** first-bytes matcher.
//!
//! As sketched in `docs/08` Phase 9 ("a generic bounded `regex-firstbytes`,
//! keeps `regex` off the core routing path"). Since the data-plane-completion
//! "per-sniffer config" work (ADR 16a) the ABI carries a
//! `settings.sniffers.modules[].config` string, so the pattern is supplied at
//! config time rather than compiled in.
//!
//! Deliberately **not** a full regex engine — `regex` (or even
//! `regex-lite` / `regex-automata`) is real weight to carry into every call's
//! fresh WASM instance, and a proxy sniffer only ever needs to answer "does the
//! prefix look like X". This is an `O(n)`, allocation-free byte matcher over a
//! tiny hand-written pattern language.
//!
//! ## Config grammar
//! ```text
//! config   := [ "key:" NAME "|" ] pattern { "|" pattern }
//! pattern  := [ "@" OFFSET " " ] ( "hex:" HEXDIGITS | "ascii:" TEXT )
//! ```
//! - Whitespace around each `|`-separated segment is trimmed, except that
//!   spaces at the end of an `ascii:` pattern are part of the payload:
//!   `ascii:GET ` matches `GET /` but not `GETX`. Trailing `\r`, `\n` and
//!   `\t` are always trimmed, so a pattern pasted with a newline still works.
//!   Since 0.1.1 this also means `ascii:GET | ascii:POST` (spaces around the
//!   separator) matches `"GET "` (with the space) and `"POST"`, not
//!   `"GET"`; write `ascii:GET|ascii:POST` if no space is meant.
//! - `key:` (optional, must be the first segment) sets the recognised hint's
//!   `key`; default `"firstbytes"`.
//! - `@OFFSET ` (decimal, ≤ [`MAX_OFFSET`]) shifts where the literal must
//!   appear; default `0`.
//! - A datagram is recognised if **any** pattern's literal bytes are a prefix
//!   of `first[offset..]`.
//! - Empty segments are skipped. Up to [`MAX_PATTERNS`] patterns are considered;
//!   a malformed one makes the whole config match nothing (no panic, no partial
//!   behaviour).
//!
//! Examples: `ascii:GET ` — HTTP-ish. `key:a2s|@0 hex:ffffffff` — Source-engine
//! query magic, tagged `a2s`. `hex:1603|ascii:\x16\x03` — a TLS record start.

/// Cap on `@OFFSET` — a pattern beyond this is treated as unmatched rather than
/// walking an arbitrarily large prefix.
pub const MAX_OFFSET: usize = 512;
/// Cap on how many `|`-separated patterns are evaluated.
pub const MAX_PATTERNS: usize = 32;

/// Recognise `first` against `config` (see the module docs for the grammar).
/// Pure and host-independent so it's unit tested directly; `sniff` below is the
/// thin ABI wrapper the host calls.
pub fn recognise<'a>(first: &[u8], config: &'a [u8]) -> Option<wayhouse_sniffer_abi::Hint<'a>> {
    let config = std::str::from_utf8(config).ok()?;
    let mut segments = config.split('|').map(trim_segment);

    // Optional leading `key:NAME`.
    let mut key = "firstbytes";
    let first_seg = segments.clone().next()?;
    if let Some(name) = first_seg.strip_prefix("key:") {
        if name.is_empty() {
            return None;
        }
        key = name;
        segments.next(); // consume it
    }

    // Every pattern is looked at, also after a match, so whether the config is well formed
    // does not depend on the input.
    let mut matched = false;
    for seg in segments.filter(|s| !s.is_empty()).take(MAX_PATTERNS) {
        matched |= pattern_matches(first, seg)?;
    }

    matched.then_some(wayhouse_sniffer_abi::Hint {
        key: Some(key),
        ..Default::default()
    })
}

/// Trim the whitespace around a segment, but keep the trailing spaces of an
/// `ascii:` pattern: they are payload (`ascii:GET `), not separator. A pasted
/// trailing `\r`, `\n` or `\t` is still trimmed.
fn trim_segment(seg: &str) -> &str {
    let seg = seg.trim_start();
    let payload = seg.strip_prefix('@').map_or(seg, |rest| {
        rest.split_once(' ')
            .map_or("", |(_, spec)| spec.trim_start())
    });
    if payload.starts_with("ascii:") {
        seg.trim_end_matches(['\r', '\n', '\t'])
    } else {
        seg.trim_end()
    }
}

/// `Some(true)` = the pattern's literal is a prefix of `first[offset..]`,
/// `Some(false)` = well-formed but no match, `None` = malformed pattern.
fn pattern_matches(first: &[u8], seg: &str) -> Option<bool> {
    let (offset, spec) = match seg.strip_prefix('@') {
        Some(rest) => {
            let (digits, spec) = rest.split_once(' ')?;
            (digits.parse().ok()?, spec.trim_start())
        }
        None => (0, seg),
    };
    // An offset past the cap or past the peeked bytes is a clean miss, not a malformed
    // pattern.
    let hay = (offset <= MAX_OFFSET)
        .then(|| first.get(offset..))
        .flatten();

    if let Some(hex) = spec.strip_prefix("hex:") {
        let hex = hex.as_bytes();
        if !hex.len().is_multiple_of(2) || !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        Some(hay.is_some_and(|h| hex_is_prefix(h, hex)))
    } else {
        let text = spec.strip_prefix("ascii:")?.as_bytes();
        Some(hay.is_some_and(|h| h.starts_with(text)))
    }
}

/// Whether the bytes encoded by `hex` (an even number of hex digits) are a prefix of `hay`,
/// without allocating.
fn hex_is_prefix(hay: &[u8], hex: &[u8]) -> bool {
    let digit = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
    hay.len() >= hex.len() / 2
        && hex
            .as_chunks::<2>()
            .0
            .iter()
            .zip(hay)
            .all(|(&[hi, lo], &b)| digit(hi) * 16 + digit(lo) == b)
}

/// # Safety
/// See `wayhouse_sniffer_abi::input`'s safety note — the pointer/length pairs must be
/// exactly what the host passed to this export.
#[no_mangle]
pub unsafe extern "C" fn sniff(in_ptr: u32, in_len: u32, cfg_ptr: u32, cfg_len: u32) -> i64 {
    let first = wayhouse_sniffer_abi::input(in_ptr, in_len);
    let config = wayhouse_sniffer_abi::config(cfg_ptr, cfg_len);
    match recognise(first, config) {
        Some(hint) => wayhouse_sniffer_abi::emit_hint(&hint),
        None => wayhouse_sniffer_abi::NOT_RECOGNISED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_prefix_matches_and_tags_the_default_key() {
        let hint = recognise(b"GET /health HTTP/1.1\r\n", b"ascii:GET ").unwrap();
        assert_eq!(hint.key, Some("firstbytes"));
        assert!(recognise(b"POST /x HTTP/1.1\r\n", b"ascii:GET ").is_none());
    }

    #[test]
    fn trailing_space_in_an_ascii_pattern_is_payload() {
        assert!(recognise(b"GET /", b"ascii:GET ").is_some());
        assert!(recognise(b"GETX", b"ascii:GET ").is_none());
        assert!(recognise(b"GET /", b"@0 ascii:GET ").is_some());
        assert!(recognise(b"GETX", b"@0 ascii:GET ").is_none());
        assert!(recognise(b"GETX", b"key:http|ascii:GET ").is_none());
        // Separator whitespace is still trimmed for hex and around key:.
        assert!(recognise(b"\xff\xff", b"key:a2s | hex:ffff ").is_some());
        assert!(recognise(b"POST /", b"ascii:GET | ascii:POST ").is_some());
    }

    #[test]
    fn trailing_newline_cr_or_tab_in_an_ascii_pattern_is_not_payload() {
        for cfg in [
            &b"ascii:GET\n"[..],
            b"ascii:GET\r\n",
            b"ascii:GET\t",
            b"@0 ascii:GET\n",
        ] {
            assert!(recognise(b"GETX", cfg).is_some(), "{cfg:?}");
        }
        // Spaces stay payload, even in front of a pasted newline.
        assert!(recognise(b"GET /", b"ascii:GET \n").is_some());
        assert!(recognise(b"GETX", b"ascii:GET \n").is_none());
    }

    #[test]
    fn hex_prefix_at_an_offset() {
        // Source-engine A2S: 0xFFFFFFFF then a query byte.
        let pkt = b"\xff\xff\xff\xffTSource Engine Query\0";
        assert!(recognise(pkt, b"hex:ffffffff").unwrap().key == Some("firstbytes"));
        assert!(recognise(pkt, b"@4 hex:54").is_some()); // 'T' at offset 4
        assert!(recognise(pkt, b"@4 hex:55").is_none()); // 'U' — no
    }

    #[test]
    fn key_prefix_sets_the_hint_key() {
        let hint = recognise(b"\xff\xff\xff\xffT", b"key:a2s|hex:ffffffff").unwrap();
        assert_eq!(hint.key, Some("a2s"));
    }

    #[test]
    fn any_alternative_matches() {
        let cfg = b"ascii:GET |ascii:POST |hex:1603";
        assert!(recognise(b"POST / HTTP/1.1", cfg).is_some());
        assert!(recognise(b"\x16\x03\x01hello", cfg).is_some());
        assert!(recognise(b"\xff\xff\xff\xff", cfg).is_none());
    }

    #[test]
    fn empty_or_malformed_config_matches_nothing() {
        assert!(recognise(b"anything", b"").is_none());
        assert!(recognise(b"anything", b"not-a-spec").is_none()); // no hex:/ascii: prefix
        assert!(recognise(b"anything", b"hex:xyz").is_none()); // bad hex
        assert!(recognise(b"anything", b"key:").is_none()); // empty key
        assert!(recognise(b"\xff", b"hex:ff").is_some()); // sanity: still works
    }

    #[test]
    fn offset_past_the_cap_or_the_buffer_is_a_clean_miss() {
        assert!(recognise(b"short", b"@9 hex:00").is_none()); // past the buffer
        assert!(recognise(&[0u8; 1000], b"@600 hex:00").is_none()); // past MAX_OFFSET
    }

    #[test]
    fn a_malformed_segment_anywhere_means_no_input_matches() {
        // After the pattern that matches, after an empty segment, and in hex digits a
        // shorter or different input never reaches.
        for cfg in [
            &b"ascii:GET|nonsense"[..],
            b"ascii:GET||nonsense",
            b"ascii:GET|hex:00zz",
            b"ascii:GET|hex:000",
        ] {
            assert!(recognise(b"GET /", cfg).is_none(), "{cfg:?}");
        }
    }

    #[test]
    fn an_empty_segment_does_not_hide_the_patterns_after_it() {
        assert!(recognise(b"POST /", b"ascii:GET||ascii:POST").is_some());
        assert!(recognise(b"GET /", b"ascii:GET|").is_some());
        assert!(recognise(b"GET /", b"key:http||ascii:GET").is_some());
    }
}
