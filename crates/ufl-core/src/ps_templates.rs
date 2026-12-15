//! Load PowerShell helpers from `scripts/` and fill `@@TOKEN@@` placeholders.
//!
//! Scripts use `param(... = '@@TOKEN@@')` so they stay valid `.ps1` for IDE tooling;
//! Rust substitutes tokens before piping the script over SSH stdin.

/// Fill every `@@NAME@@` placeholder. Unknown tokens are left unchanged.
pub fn fill(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (key, value) in pairs {
        let needle = format!("@@{key}@@");
        out = out.replace(&needle, value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_tokens() {
        let t = "A=@@A@@ B=@@B@@";
        assert_eq!(fill(t, &[("A", "1"), ("B", "2")]), "A=1 B=2");
    }
}
