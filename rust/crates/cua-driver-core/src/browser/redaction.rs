// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Multi-layer browser snapshot, URL, and screenshot redaction plus invisible
//! Unicode sanitization.
//!
//! Layers:
//! 1. Invisible Unicode stripping (C0/C1 controls, DEL, soft hyphen,
//!    zero-width/bidi overrides & isolates, PUA, and Unicode Tags).
//! 2. `data-sensitive` sealing propagated downward across children, open
//!    shadow roots, and same-process iframes (descendant `data-sensitive="false"`
//!    cannot unseal a sealed ancestor).
//! 3. High-precision sensitive input classification (`type`, `autocomplete`,
//!    and bounded semantic metadata).
//! 4. Inline secret scrubbing (PEM keys, Bearer/Basic headers, JWTs,
//!    standard API/cloud/VCS token prefixes, and Luhn-validated payment cards).
//! 5. URL sanitization (stripping `userinfo@` and redacting sensitive query /
//!    fragment values strictly after raw-URL origin-scope and manifest checks).
//! 6. Scoped screenshot CSS masking for `[data-sensitive]:not([data-sensitive="false"])`
//!    with zero DOM mutation when absent and unconditional cleanup afterward.

use std::collections::HashMap;

use url::Url;

pub(crate) const REDACTED: &str = "[REDACTED]";

/// Probes the document, open shadow roots, and accessible same-origin iframes
/// for `[data-sensitive]:not([data-sensitive="false"])`. Performs zero DOM
/// mutation and returns `false` when no matching element exists; otherwise
/// injects an opaque black-box `<style data-cua-sensitive-mask="1">` into each
/// affected root and returns `true`.
pub(crate) const SENSITIVE_MASK_APPLY_JS: &str = r#"(() => {
  /* cua_sensitive_mask_apply */
  const SELECTOR = '[data-sensitive]:not([data-sensitive="false"])';
  const ATTR = 'data-cua-sensitive-mask';
  const CSS = `${SELECTOR}, ${SELECTOR} * {
    background: #000 !important;
    background-color: #000 !important;
    background-image: none !important;
    color: #000 !important;
    border-color: #000 !important;
    text-shadow: none !important;
    box-shadow: none !important;
    caret-color: transparent !important;
    -webkit-text-fill-color: #000 !important;
  }
  ${SELECTOR} img, ${SELECTOR} svg, ${SELECTOR} video, ${SELECTOR} canvas, ${SELECTOR} iframe, ${SELECTOR} picture {
    opacity: 0 !important;
  }`;
  const FULL_CSS = `:host, :host *, html, body, body * {
    background: #000 !important;
    background-color: #000 !important;
    background-image: none !important;
    color: #000 !important;
    border-color: #000 !important;
    text-shadow: none !important;
    box-shadow: none !important;
    caret-color: transparent !important;
    -webkit-text-fill-color: #000 !important;
  }
  img, svg, video, canvas, iframe, picture {
    opacity: 0 !important;
  }`;
  let applied = false;
  const inject = (root, ownerDoc, css) => {
    if (!root || !ownerDoc) return;
    if (root.querySelector && root.querySelector(`style[${ATTR}="1"]`)) {
      applied = true;
      return;
    }
    const style = ownerDoc.createElement('style');
    style.setAttribute(ATTR, '1');
    style.textContent = css;
    const target = root.nodeType === 9 ? (root.head || root.documentElement) : root;
    if (target) {
      target.appendChild(style);
      applied = true;
    }
  };
  const visitRoot = (root, ownerDoc, inheritedSealed) => {
    if (!root) return;
    let hasLocal = false;
    try {
      hasLocal = Boolean(root.querySelector && root.querySelector(SELECTOR));
    } catch (_) {}
    if (inheritedSealed) {
      inject(root, ownerDoc, FULL_CSS);
    } else if (hasLocal) {
      inject(root, ownerDoc, CSS);
    }
    let elements = [];
    try {
      elements = root.querySelectorAll ? Array.from(root.querySelectorAll('*')) : [];
    } catch (_) {}
    for (const el of elements) {
      let elSealed = inheritedSealed;
      if (!elSealed) {
        try {
          elSealed = Boolean(el.closest && el.closest(SELECTOR));
        } catch (_) {}
      }
      if (el.shadowRoot) {
        visitRoot(el.shadowRoot, ownerDoc, elSealed);
      }
      if (el.tagName === 'IFRAME') {
        try {
          const childDoc = el.contentDocument;
          if (childDoc) {
            visitRoot(childDoc, childDoc, elSealed);
          }
        } catch (_) {}
      }
    }
  };
  visitRoot(document, document, false);
  return applied;
})()"#;

/// Unconditionally removes every `<style data-cua-sensitive-mask="1">`
/// injected across the document, open shadow roots, and same-origin iframes.
pub(crate) const SENSITIVE_MASK_REMOVE_JS: &str = r#"(() => {
  /* cua_sensitive_mask_remove */
  const ATTR = 'data-cua-sensitive-mask';
  let removed = 0;
  const visitRoot = (root) => {
    if (!root) return;
    try {
      const styles = root.querySelectorAll ? root.querySelectorAll(`style[${ATTR}="1"]`) : [];
      for (const s of styles) {
        s.remove();
        removed += 1;
      }
    } catch (_) {}
    let elements = [];
    try {
      elements = root.querySelectorAll ? Array.from(root.querySelectorAll('*')) : [];
    } catch (_) {}
    for (const el of elements) {
      if (el.shadowRoot) {
        visitRoot(el.shadowRoot);
      }
      if (el.tagName === 'IFRAME') {
        try {
          if (el.contentDocument) {
            visitRoot(el.contentDocument);
          }
        } catch (_) {}
      }
    }
  };
  visitRoot(document);
  return removed;
})()"#;

/// Returns `true` for control, invisible formatting, bidi override/isolate,
/// private-use, and Unicode Tag characters that should be stripped from
/// reported browser text.
pub(crate) fn is_stripped_unicode(ch: char) -> bool {
    match ch {
        // C0 controls except standard whitespace (\t, \n, \r).
        '\u{0000}'..='\u{0008}' | '\u{000B}'..='\u{000C}' | '\u{000E}'..='\u{001F}' => true,
        // DEL and C1 controls.
        '\u{007F}'..='\u{009F}' => true,
        // Soft hyphen.
        '\u{00AD}' => true,
        // Zero-width chars and LRM/RLM.
        '\u{200B}'..='\u{200F}' => true,
        // Bidi embeddings and overrides.
        '\u{202A}'..='\u{202E}' => true,
        // Word joiner and invisible mathematical operators.
        '\u{2060}'..='\u{2064}' => true,
        // Bidi isolates.
        '\u{2066}'..='\u{2069}' => true,
        // Byte order mark / ZWNBSP.
        '\u{FEFF}' => true,
        // BMP Private Use Area.
        '\u{E000}'..='\u{F8FF}' => true,
        // Unicode Tags block.
        '\u{E0000}'..='\u{E007F}' => true,
        // Supplementary Private Use Areas A and B.
        '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}' => true,
        _ => false,
    }
}

/// Strips invisible/control/bidi/PUA/tag code points from `input`.
pub(crate) fn sanitize_unicode(input: &str) -> String {
    input
        .chars()
        .filter(|&ch| !is_stripped_unicode(ch))
        .collect()
}

/// Sanitizes invisible Unicode, collapses whitespace (converting NBSP/figure/
/// narrow-NBSP to ASCII spaces), scrubs inline secrets, and bounds output to
/// `max_chars` Unicode scalar values.
pub(crate) fn clean_and_scrub_semantic_text(input: &str, max_chars: usize) -> Option<String> {
    let cleaned = input
        .chars()
        .filter(|&ch| !is_stripped_unicode(ch))
        .map(|ch| match ch {
            '\u{00A0}' | '\u{2007}' | '\u{202F}' => ' ',
            _ => ch,
        })
        .collect::<String>();
    let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    let scrubbed = scrub_inline_secrets(&normalized);
    if scrubbed.is_empty() {
        return None;
    }
    Some(scrubbed.chars().take(max_chars).collect())
}

/// Strips invisible Unicode and scrubs inline secrets without collapsing
/// newlines or internal spacing beyond secret replacement.
pub(crate) fn sanitize_and_scrub_text(input: &str) -> String {
    let sanitized = sanitize_unicode(input);
    scrub_inline_secrets(&sanitized)
}

/// Returns `true` when a `data-sensitive` attribute value seals its subtree.
/// Only an explicit `"false"` (case-insensitive, trimmed) declines to seal;
/// presence with `""`, `"true"`, or any other value seals.
pub(crate) fn is_data_sensitive_attr_value(value: &str) -> bool {
    !value.trim().eq_ignore_ascii_case("false")
}

/// Returns `true` when `attrs` carries a sealing `data-sensitive` attribute.
pub(crate) fn has_data_sensitive_seal(attrs: &HashMap<String, String>) -> bool {
    attrs
        .get("data-sensitive")
        .is_some_and(|v| is_data_sensitive_attr_value(v))
}

const SENSITIVE_AUTOCOMPLETE_TOKENS: &[&str] = &[
    "current-password",
    "new-password",
    "one-time-code",
    "cc-number",
    "cc-csc",
    "cc-exp",
    "cc-exp-month",
    "cc-exp-year",
    "cc-name",
];

const SENSITIVE_SINGLE_WORDS: &[&str] = &[
    "cvv",
    "cvc",
    "csc",
    "otp",
    "pin",
    "passcode",
    "password",
    "passwd",
    "passphrase",
    "ssn",
    "secret",
];

const SENSITIVE_CODE_QUALIFIERS: &[&str] = &[
    "verification",
    "security",
    "auth",
    "authentication",
    "onetime",
    "2fa",
    "mfa",
    "sms",
    "login",
    "confirmation",
    "recovery",
    "backup",
];

/// Classifies whether an element is a sensitive input whose value must be
/// redacted. Checks `type`, `autocomplete`, and high-precision semantic
/// metadata (never matching bare `"code"`).
pub(crate) fn is_sensitive_input(
    tag: &str,
    attrs: &HashMap<String, String>,
    ax_name: Option<&str>,
) -> bool {
    let tag_lower = tag.to_ascii_lowercase();
    let is_input_like = matches!(tag_lower.as_str(), "input" | "textarea")
        || attrs.get("role").is_some_and(|role| {
            matches!(
                role.trim().to_ascii_lowercase().as_str(),
                "textbox" | "searchbox" | "spinbutton"
            )
        });
    if !is_input_like {
        return false;
    }

    if tag_lower == "input"
        && attrs.get("type").is_some_and(|kind| {
            let k = kind.trim().to_ascii_lowercase();
            k == "password" || k == "tel"
        })
    {
        return true;
    }

    if let Some(ac) = attrs.get("autocomplete") {
        let sanitized = sanitize_unicode(ac);
        if sanitized.split_ascii_whitespace().any(|tok| {
            let lower = tok.to_ascii_lowercase();
            SENSITIVE_AUTOCOMPLETE_TOKENS.contains(&lower.as_str())
        }) {
            return true;
        }
    }

    for key in ["name", "id", "aria-label", "placeholder", "title"] {
        if let Some(val) = attrs.get(key) {
            if metadata_indicates_sensitive(val) {
                return true;
            }
        }
    }

    if let Some(name) = ax_name {
        if metadata_indicates_sensitive(name) {
            return true;
        }
    }

    false
}

/// Tokenizes metadata on non-alphanumeric boundaries and camelCase transitions
/// so `"cardNumber"`, `"one-time code"`, `"2faCode"`, and `"user_passwd"` match
/// precisely without false positives on `"promo code"`, `"zipCode"`,
/// `"shipping"`, or `"assignee"`.
fn tokenize_metadata(raw: &str) -> Vec<String> {
    let clean = sanitize_unicode(raw);
    let chars: Vec<char> = clean.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();

    for i in 0..chars.len() {
        let ch = chars[i];
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        let prev = if i > 0 { Some(chars[i - 1]) } else { None };
        let next = chars.get(i + 1).copied();
        let camel_boundary = !current.is_empty()
            && ch.is_ascii_uppercase()
            && prev.is_some_and(|p| {
                p.is_ascii_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()))
            });
        if camel_boundary {
            tokens.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn metadata_indicates_sensitive(raw: &str) -> bool {
    let tokens = tokenize_metadata(raw);
    if tokens.is_empty() {
        return false;
    }

    for token in &tokens {
        if SENSITIVE_SINGLE_WORDS.contains(&token.as_str()) {
            return true;
        }
    }

    for pair in tokens.windows(2) {
        let (a, b) = (pair[0].as_str(), pair[1].as_str());
        if (a == "social" && b == "security") || (a == "card" && b == "number") {
            return true;
        }
        if b == "code" && SENSITIVE_CODE_QUALIFIERS.contains(&a) {
            return true;
        }
    }

    for triple in tokens.windows(3) {
        if triple[0] == "one" && triple[1] == "time" && triple[2] == "code" {
            return true;
        }
    }

    false
}

/// Scrubs inline secrets from arbitrary text:
/// - PEM private key blocks
/// - `Bearer` / `Basic` authorization headers
/// - 3-segment JWTs
/// - Standard API / cloud / VCS token prefixes
/// - 13–19 digit sequences passing Luhn (non-Luhn numeric IDs left untouched)
pub(crate) fn scrub_inline_secrets(input: &str) -> String {
    let s = scrub_pem_private_keys(input);
    let s = scrub_auth_headers(&s);
    let s = scrub_jwts(&s);
    let s = scrub_prefixed_tokens(&s);
    scrub_luhn_numbers(&s)
}

fn scrub_pem_private_keys(input: &str) -> String {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    const PRIVATE_KEY_END: &str = "PRIVATE KEY-----";
    if !input.contains(BEGIN_PREFIX) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(BEGIN_PREFIX) {
        let candidate = &rest[start..];
        let header_end_rel = candidate.find("-----").and_then(|_| {
            candidate[BEGIN_PREFIX.len()..]
                .find(PRIVATE_KEY_END)
                .map(|idx| BEGIN_PREFIX.len() + idx + PRIVATE_KEY_END.len())
        });
        let Some(header_end) = header_end_rel else {
            out.push_str(&rest[..start + BEGIN_PREFIX.len()]);
            rest = &rest[start + BEGIN_PREFIX.len()..];
            continue;
        };
        let label_slice = &candidate[BEGIN_PREFIX.len()..header_end - 5];
        if !label_slice
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
        {
            out.push_str(&rest[..start + BEGIN_PREFIX.len()]);
            rest = &rest[start + BEGIN_PREFIX.len()..];
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str(REDACTED);
        let end_marker = format!("-----END {label_slice}-----");
        if let Some(end_idx) = candidate[header_end..].find(&end_marker) {
            let after_end = header_end + end_idx + end_marker.len();
            rest = &candidate[after_end..];
        } else {
            // Truncated private key block: redact through the remainder of the string.
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn is_auth_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
}

fn scrub_auth_headers(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary_ok {
            let scheme = if bytes[i..].len() >= 7
                && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
                && matches!(bytes[i + 6], b' ' | b'\t')
            {
                Some(6)
            } else if bytes[i..].len() >= 6
                && bytes[i..i + 5].eq_ignore_ascii_case(b"basic")
                && matches!(bytes[i + 5], b' ' | b'\t')
            {
                Some(5)
            } else {
                None
            };
            if let Some(scheme_len) = scheme {
                let mut tok_start = i + scheme_len;
                while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                    tok_start += 1;
                }
                if !input[tok_start..].starts_with(REDACTED) {
                    let mut tok_end = tok_start;
                    while tok_end < bytes.len() && is_auth_token_byte(bytes[tok_end]) {
                        tok_end += 1;
                    }
                    if tok_end - tok_start >= 8 {
                        out.push_str(&input[i..tok_start]);
                        out.push_str(REDACTED);
                        i = tok_end;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn scrub_jwts(input: &str) -> String {
    if !input.contains("eyJ") {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !is_b64url_byte(bytes[i - 1]);
        if boundary_ok && bytes[i..].starts_with(b"eyJ") {
            let mut p1 = i;
            while p1 < bytes.len() && is_b64url_byte(bytes[p1]) {
                p1 += 1;
            }
            if p1 - i >= 7 && p1 < bytes.len() && bytes[p1] == b'.' {
                let s2 = p1 + 1;
                let mut p2 = s2;
                while p2 < bytes.len() && is_b64url_byte(bytes[p2]) {
                    p2 += 1;
                }
                if p2 - s2 >= 7 && p2 < bytes.len() && bytes[p2] == b'.' {
                    let s3 = p2 + 1;
                    let mut p3 = s3;
                    while p3 < bytes.len() && is_b64url_byte(bytes[p3]) {
                        p3 += 1;
                    }
                    if p3 - s3 >= 8 {
                        out.push_str(REDACTED);
                        i = p3;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_prefixed_token(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = &bytes[start..];

    // SendGrid: SG.<16+>.<16+>
    if rest.starts_with(b"SG.") {
        let mut p1 = 3;
        while p1 < rest.len() && is_b64url_byte(rest[p1]) {
            p1 += 1;
        }
        if p1 - 3 >= 16 && p1 < rest.len() && rest[p1] == b'.' {
            let mut p2 = p1 + 1;
            while p2 < rest.len() && is_b64url_byte(rest[p2]) {
                p2 += 1;
            }
            if p2 - (p1 + 1) >= 16 {
                return Some(start + p2);
            }
        }
    }

    // AWS Access Key ID: AKIA / ASIA + 16 uppercase alnum
    if (rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA")) && rest.len() >= 20 {
        let all_upper_alnum = rest[4..20]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        let trailing_ok =
            rest.len() == 20 || !(rest[20].is_ascii_alphanumeric() || rest[20] == b'_');
        if all_upper_alnum && trailing_ok {
            return Some(start + 20);
        }
    }

    // Google API Key: AIza + 35 b64url chars
    if rest.starts_with(b"AIza") && rest.len() >= 39 {
        let body_ok = rest[4..39].iter().all(|&b| is_b64url_byte(b));
        let trailing_ok = rest.len() == 39 || !is_b64url_byte(rest[39]);
        if body_ok && trailing_ok {
            return Some(start + 39);
        }
    }

    // (prefix, min_tail_len, allow_underscore, allow_hyphen)
    const RULES: &[(&[u8], usize, bool, bool)] = &[
        (b"github_pat_", 20, true, false),
        (b"ghp_", 20, false, false),
        (b"gho_", 20, false, false),
        (b"ghu_", 20, false, false),
        (b"ghs_", 20, false, false),
        (b"ghr_", 20, false, false),
        (b"glpat-", 16, true, true),
        (b"xoxb-", 10, false, true),
        (b"xoxa-", 10, false, true),
        (b"xoxp-", 10, false, true),
        (b"xoxr-", 10, false, true),
        (b"xoxs-", 10, false, true),
        (b"sk_live_", 16, false, false),
        (b"sk_test_", 16, false, false),
        (b"rk_live_", 16, false, false),
        (b"rk_test_", 16, false, false),
        (b"whsec_", 16, false, false),
        (b"npm_", 20, false, false),
        (b"pypi-", 20, true, true),
        (b"hf_", 20, false, false),
        (b"sk-", 20, true, true),
    ];

    for &(prefix, min_tail, allow_underscore, allow_hyphen) in RULES {
        if rest.starts_with(prefix) {
            let mut end = prefix.len();
            while end < rest.len() {
                let b = rest[end];
                let ok = b.is_ascii_alphanumeric()
                    || (allow_underscore && b == b'_')
                    || (allow_hyphen && b == b'-');
                if !ok {
                    break;
                }
                end += 1;
            }
            if end - prefix.len() >= min_tail {
                return Some(start + end);
            }
        }
    }

    None
}

fn scrub_prefixed_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary_ok {
            if let Some(end) = match_prefixed_token(bytes, i) {
                out.push_str(REDACTED);
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn luhn_valid(digits: &[u8]) -> bool {
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    if digits.iter().all(|&d| d == digits[0]) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut val = u32::from(d - b'0');
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn scrub_luhn_numbers(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev_is_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
        if bytes[i].is_ascii_digit() && !prev_is_alnum {
            let mut j = i;
            let mut digits = Vec::with_capacity(20);
            let mut last_was_sep = false;
            while j < bytes.len() {
                let b = bytes[j];
                if b.is_ascii_digit() {
                    digits.push(b);
                    last_was_sep = false;
                    j += 1;
                } else if (b == b' ' || b == b'-')
                    && !last_was_sep
                    && j + 1 < bytes.len()
                    && bytes[j + 1].is_ascii_digit()
                {
                    last_was_sep = true;
                    j += 1;
                } else {
                    break;
                }
            }
            let next_is_alnum = j < bytes.len() && bytes[j].is_ascii_alphanumeric();
            if !next_is_alnum && luhn_valid(&digits) {
                out.push_str(REDACTED);
                i = j;
                continue;
            }
            out.push_str(&input[i..j]);
            i = j;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "auth",
    "auth_token",
    "authorization",
    "api_key",
    "apikey",
    "key",
    "secret",
    "client_secret",
    "password",
    "passwd",
    "pwd",
    "pass",
    "session",
    "session_id",
    "sessionid",
    "sid",
    "sig",
    "signature",
    "code",
    "jwt",
    "bearer",
    "credential",
    "private_key",
    "x-amz-security-token",
    "x-amz-signature",
    "x-amz-credential",
    "x-api-key",
    "oauth_token",
    "oauth_token_secret",
    "csrf_token",
    "xsrf_token",
];

fn is_sensitive_query_key(raw_key: &str) -> bool {
    let decoded = url::form_urlencoded::parse(raw_key.as_bytes())
        .next()
        .map(|(k, _)| k.into_owned())
        .unwrap_or_else(|| raw_key.to_owned());
    let lower = decoded.trim().to_ascii_lowercase();
    if SENSITIVE_QUERY_KEYS.contains(&lower.as_str()) {
        return true;
    }
    let underscored = lower.replace('-', "_");
    SENSITIVE_QUERY_KEYS.contains(&underscored.as_str())
}

fn sanitize_query_like(raw: &str) -> String {
    raw.split('&')
        .map(|pair| {
            let Some((key, val)) = pair.split_once('=') else {
                return scrub_inline_secrets(pair);
            };
            if is_sensitive_query_key(key) {
                if val.is_empty() {
                    format!("{key}=")
                } else {
                    format!("{key}={REDACTED}")
                }
            } else {
                format!("{key}={}", scrub_inline_secrets(val))
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Sanitizes a reported URL (`page.url`, `tabs[].url`, `href`, etc.) by:
/// 1. Stripping invisible Unicode.
/// 2. Stripping `userinfo@` (`username:password@`).
/// 3. Redacting sensitive query parameter and fragment values (and scrubbing
///    inline secrets in remaining values).
///
/// Always run `origin_scope` and capability-manifest checks on the raw URL
/// BEFORE calling `sanitize_url` for reported outputs.
pub(crate) fn sanitize_url(raw: &str) -> String {
    let clean = sanitize_unicode(raw);
    if clean.is_empty() {
        return clean;
    }

    if let Ok(mut parsed) = Url::parse(&clean) {
        return sanitize_parsed_url(&mut parsed);
    }

    // Handle relative hrefs (e.g. "/callback?code=abc&page=1#access_token=xyz").
    if clean.starts_with('/') || clean.starts_with('?') || clean.starts_with('#') {
        const DUMMY_ORIGIN: &str = "https://relative.invalid";
        if let Ok(base) = Url::parse(DUMMY_ORIGIN) {
            if let Ok(mut parsed) = base.join(&clean) {
                let sanitized = sanitize_parsed_url(&mut parsed);
                if let Some(stripped) = sanitized.strip_prefix(DUMMY_ORIGIN) {
                    if clean.starts_with('?') || clean.starts_with('#') {
                        if let Some(trimmed) = stripped.strip_prefix('/') {
                            return trimmed.to_owned();
                        }
                    }
                    return stripped.to_owned();
                }
            }
        }
    }

    scrub_inline_secrets(&clean)
}

fn sanitize_parsed_url(parsed: &mut Url) -> String {
    if !parsed.cannot_be_a_base() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }
    let sanitized_query = parsed.query().map(sanitize_query_like);
    let sanitized_fragment = parsed.fragment().map(|frag| {
        if frag.contains('=') {
            sanitize_query_like(frag)
        } else {
            scrub_inline_secrets(frag)
        }
    });
    parsed.set_query(None);
    parsed.set_fragment(None);
    let mut out = parsed.to_string();
    if let Some(query) = sanitized_query {
        out.push('?');
        out.push_str(&query);
    }
    if let Some(fragment) = sanitized_fragment {
        out.push('#');
        out.push_str(&fragment);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn invisible_unicode_sanitization_strips_controls_bidi_pua_and_tags() {
        let raw = "a\u{0000}\u{0007}\u{007F}\u{0085}b\u{00AD}c\u{200B}\u{200E}\u{200F}\u{202A}\u{202E}\u{2066}\u{2069}d\u{E001}\u{F8FF}e\u{E0001}\u{E0061}\u{E007F}f\u{F0000}\u{100000}g";
        assert_eq!(sanitize_unicode(raw), "abcdefg");
        assert_eq!(
            clean_and_scrub_semantic_text("\u{e001} Reply\u{00a0}now \u{f8ff}", 1000).as_deref(),
            Some("Reply now")
        );
    }

    #[test]
    fn sensitive_input_classification_is_high_precision() {
        assert!(is_sensitive_input("input", &attrs(&[("type", "password")]), None));
        assert!(is_sensitive_input("input", &attrs(&[("type", "tel")]), None));
        assert!(is_sensitive_input(
            "input",
            &attrs(&[("type", "text"), ("autocomplete", "billing cc-csc")]),
            None
        ));
        assert!(is_sensitive_input(
            "input",
            &attrs(&[("type", "text"), ("autocomplete", "one-time-code")]),
            None
        ));
        for meta in [
            "cvv",
            "cardNumber",
            "social_security_number",
            "userPasswd",
            "backup_code",
            "Verification Code",
            "one-time code",
            "2faCode",
            "sms code",
            "passphrase",
            "client_secret",
            "otp",
            "pin",
            "ssn",
            "pass\u{200B}word",
        ] {
            assert!(
                is_sensitive_input("input", &attrs(&[("aria-label", meta)]), None),
                "expected sensitive: {meta:?}"
            );
        }
        // Negative cases: bare "code" and benign words containing substrings must NOT trigger.
        for benign in [
            "code",
            "Promo code",
            "zipCode",
            "postal_code",
            "coupon code",
            "country code",
            "source_code",
            "shipping_address",
            "opinion",
            "assignee",
            "username",
            "email",
        ] {
            assert!(
                !is_sensitive_input("input", &attrs(&[("aria-label", benign)]), None),
                "false positive on benign metadata: {benign:?}"
            );
        }
    }

    #[test]
    fn inline_secret_scrubbing_catches_tokens_pem_headers_jwt_and_luhn() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        assert_eq!(scrub_inline_secrets(&format!("tok={jwt}")), "tok=[REDACTED]");

        assert_eq!(
            scrub_inline_secrets("Authorization: Bearer abcdef1234567890"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            scrub_inline_secrets("Header Basic dXNlcjpwYXNzMTIzNA=="),
            "Header Basic [REDACTED]"
        );

        let pem = "prefix -----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY----- suffix";
        assert_eq!(scrub_inline_secrets(pem), "prefix [REDACTED] suffix");

        assert_eq!(
            scrub_inline_secrets("aws AKIAIOSFODNN7EXAMPLE ok"),
            "aws [REDACTED] ok"
        );
        assert_eq!(
            scrub_inline_secrets("gh ghp_1234567890abcdefghijklmnop ok"),
            "gh [REDACTED] ok"
        );
        assert_eq!(
            scrub_inline_secrets("stripe sk_live_1234567890abcdef1234 ok"),
            "stripe [REDACTED] ok"
        );
        assert_eq!(
            scrub_inline_secrets("gl glpat-1234567890abcdef1234 ok"),
            "gl [REDACTED] ok"
        );

        // Valid Luhn PAN (Visa test card) is scrubbed; non-Luhn order ID is untouched.
        assert_eq!(
            scrub_inline_secrets("Card 4111-1111-1111-1111 charged"),
            "Card [REDACTED] charged"
        );
        assert_eq!(
            scrub_inline_secrets("Card 4242 4242 4242 4242"),
            "Card [REDACTED]"
        );
        assert_eq!(
            scrub_inline_secrets("Order 1234567890123457 confirmed"),
            "Order 1234567890123457 confirmed"
        );
    }

    #[test]
    fn url_sanitization_strips_userinfo_and_redacts_sensitive_params() {
        assert_eq!(
            sanitize_url("https://alice:s3cr3t@example.test/cb?code=oauth123&page=2&token=xyz#access_token=frag999&tab=info"),
            "https://example.test/cb?code=[REDACTED]&page=2&token=[REDACTED]#access_token=[REDACTED]&tab=info"
        );
        assert_eq!(
            sanitize_url("/oauth/callback?api_key=abc123&view=grid"),
            "/oauth/callback?api_key=[REDACTED]&view=grid"
        );
        assert_eq!(
            sanitize_url("https://example.test/search?q=rust&page=3"),
            "https://example.test/search?q=rust&page=3"
        );
    }
}
