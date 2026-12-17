//! Load PowerShell helpers from `scripts/` and fill `@@TOKEN@@` placeholders.
//!
//! Scripts use `param(... = '@@TOKEN@@')` so they stay valid `.ps1` for IDE tooling;
//! Rust substitutes tokens before piping the script over SSH stdin.

use base64::Engine;

/// UTF-16LE + Base64 for PowerShell `-EncodedCommand` (Avalonia `Encoding.Unicode`).
pub fn encode_powershell_unicode_base64(script: &str) -> String {
    let bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Fill every `@@NAME@@` placeholder. Unknown tokens are left unchanged.
pub fn fill(template: &str, pairs: &[(&str, &str)]) -> String {
    // Drop a leading UTF-8 BOM if an editor saved one into `include_str!` sources.
    let mut out = template
        .strip_prefix('\u{feff}')
        .unwrap_or(template)
        .to_string();
    for (key, value) in pairs {
        let needle = format!("@@{key}@@");
        out = out.replace(&needle, value);
    }
    out
}

/// Collapse a `.ps1` to a single EncodedCommand-friendly line (drop blank/comment-only lines).
///
/// EncodedCommand scripts should already use `;` between top-level statements; this only strips comments/blank lines and joins remaining lines with a space (safe inside `{ }` blocks).
pub fn minify_for_encoded_command(template: &str) -> String {
    let body = template.strip_prefix('\u{feff}').unwrap_or(template);
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_tokens() {
        let t = "A=@@A@@ B=@@B@@";
        assert_eq!(fill(t, &[("A", "1"), ("B", "2")]), "A=1 B=2");
    }

    #[test]
    fn minify_drops_comments_and_blanks() {
        let t = "# hi\n\n$a=1\n  # note\n$b=2\n";
        assert_eq!(minify_for_encoded_command(t), "$a=1 $b=2");
    }

    #[test]
    fn encoded_command_is_utf16le_base64() {
        let b64 = encode_powershell_unicode_base64("Write-Host 'hi'");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .expect("b64");
        let u16s: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&u16s).expect("utf16"), "Write-Host 'hi'");
    }
}
