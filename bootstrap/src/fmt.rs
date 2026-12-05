/// Canonical zero-config Keel source formatter.
pub fn format_source(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut indent: i32 = 0;
    let mut prev_blank = false;

    for raw_line in src.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !prev_blank && !out.is_empty() {
                out.push('\n');
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        // Dedent lines starting with closing brace
        if trimmed.starts_with('}') {
            indent = (indent - 1).max(0);
        }

        for _ in 0..indent {
            out.push_str("    ");
        }
        out.push_str(trimmed);
        out.push('\n');

        // Adjust indent based on net braces outside strings/comments
        let mut opens = 0i32;
        let mut closes = 0i32;
        let mut in_str = false;
        let bytes = trimmed.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if !in_str && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                break;
            }
            if b == b'"' && (i == 0 || bytes[i - 1] != b'\\') {
                in_str = !in_str;
            } else if !in_str {
                if b == b'{' {
                    opens += 1;
                } else if b == b'}' {
                    closes += 1;
                }
            }
            i += 1;
        }
        let adjusted_closes = if trimmed.starts_with('}') {
            (closes - 1).max(0)
        } else {
            closes
        };
        indent = (indent + opens - adjusted_closes).max(0);
    }

    out
}
