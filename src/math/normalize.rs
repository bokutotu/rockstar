//! Token-level LaTeX math normalizer run before `latex_rust::parse`.
//!
//! Handles common LaTeX / KaTeX / MathJax idioms that `latex-rust` does not
//! directly accept:
//! - simple `\newcommand` / `\renewcommand` / `\def` macros,
//! - `\pmod{...}`, `\pod{...}`, `\sideset{...}{...}\op`, `\prescript{...}{...}{...}`,
//! - physics `\bra{...}`, `\ket{...}`, `\braket{...}`,
//! - basic mhchem `\ce{...}`,
//! - `\fbox{$...$}` -> `\boxed{...}`,
//! - `{a \atop b}` -> `\genfrac{}{}{0pt}{}{a}{b}`,
//! - bare top-level `\over` / `\choose` -> wrapped in `{...}`,
//! - top-level `\\` outside any environment -> wrapped in `\begin{gathered}...\end{gathered}`,
//! - `\left...\right` split across `\\` inside environments (inserts `\right.` / `\left.`).

use std::collections::HashMap;

pub(crate) fn normalize_latex(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // 1. Extract & expand simple `\newcommand` / `\renewcommand` / `\def` definitions.
    let expanded = expand_simple_macros(trimmed);

    // 2. Rewrite structured commands (`\pmod`, `\pod`, `\bra`, `\ket`, `\braket`, `\ce`,
    //    `\sideset`, `\prescript`, `\fbox{$...$}`, `\atop`).
    let rewritten = rewrite_commands(&expanded);

    // 3. Fix `\left ... \\ ... \right` across environment row breaks.
    let balanced = balance_left_right_across_row_breaks(&rewritten);

    // 4. Wrap bare top-level `\over` / `\choose` in `{...}`.
    let with_infix = wrap_top_level_infix(&balanced);

    // 5. Wrap bare top-level `\\` (outside any `\begin{...}...\end{...}`) in `\begin{gathered}...\end{gathered}`.
    wrap_top_level_row_breaks(&with_infix)
}

#[derive(Clone)]
struct MacroDef {
    arity: usize,
    body: String,
}

fn expand_simple_macros(input: &str) -> String {
    if !input.contains(r"\newcommand")
        && !input.contains(r"\renewcommand")
        && !input.contains(r"\def")
    {
        return input.to_string();
    }

    let mut macros: HashMap<String, MacroDef> = HashMap::new();
    let mut remainder = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let (cmd, after_cmd) = read_cmd_name(input, i);
            if cmd == "newcommand" || cmd == "renewcommand" {
                if let Some((name, def, next)) = parse_newcommand(input, after_cmd) {
                    macros.insert(name, def);
                    i = next;
                    continue;
                }
            } else if cmd == "def" {
                if let Some((name, def, next)) = parse_tex_def(input, after_cmd) {
                    macros.insert(name, def);
                    i = next;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        remainder.push(ch);
        i += ch.len_utf8();
    }

    if macros.is_empty() {
        return input.to_string();
    }

    // Up to 4 expansion passes to avoid infinite recursion on self-referential macros.
    let mut current = remainder.trim().to_string();
    for _ in 0..4 {
        let mut next_out = String::with_capacity(current.len());
        let mut changed = false;
        let b = current.as_bytes();
        let mut pos = 0;
        while pos < b.len() {
            if b[pos] == b'\\' {
                let (cmd, after_cmd) = read_cmd_name(&current, pos);
                if let Some(def) = macros.get(cmd) {
                    if def.arity == 0 {
                        next_out.push_str(&def.body);
                        // Preserve token boundary if next char is alphabetic.
                        if b.get(after_cmd).is_some_and(u8::is_ascii_alphabetic) {
                            next_out.push(' ');
                        }
                        pos = after_cmd;
                        changed = true;
                        continue;
                    } else if def.arity == 1 {
                        if let Some((arg, after_arg)) = read_arg(&current, after_cmd) {
                            next_out.push_str(&def.body.replace("#1", &arg));
                            pos = after_arg;
                            changed = true;
                            continue;
                        }
                    }
                }
            }
            let ch = current[pos..].chars().next().unwrap();
            next_out.push(ch);
            pos += ch.len_utf8();
        }
        current = next_out;
        if !changed {
            break;
        }
    }
    current
}

fn parse_newcommand(s: &str, start: usize) -> Option<(String, MacroDef, usize)> {
    let mut i = skip_ws(s, start);
    if s.as_bytes().get(i) == Some(&b'*') {
        i = skip_ws(s, i + 1);
    }
    let (name_raw, next) = if s.as_bytes().get(i) == Some(&b'{') {
        read_braced(s, i)?
    } else if s.as_bytes().get(i) == Some(&b'\\') {
        let (cmd, end) = read_cmd_name(s, i);
        (format!("\\{cmd}"), end)
    } else {
        return None;
    };
    let name = name_raw.trim().strip_prefix('\\')?.to_string();
    if name.is_empty() {
        return None;
    }
    i = skip_ws(s, next);
    let mut arity = 0usize;
    if s.as_bytes().get(i) == Some(&b'[') {
        let close = s[i + 1..].find(']')?;
        arity = s[i + 1..i + 1 + close].trim().parse().ok()?;
        i = skip_ws(s, i + 1 + close + 1);
    }
    let (body, end) = read_braced(s, i)?;
    Some((name, MacroDef { arity, body }, end))
}

fn parse_tex_def(s: &str, start: usize) -> Option<(String, MacroDef, usize)> {
    let i = skip_ws(s, start);
    if s.as_bytes().get(i) != Some(&b'\\') {
        return None;
    }
    let (cmd, after_cmd) = read_cmd_name(s, i);
    if cmd.is_empty() {
        return None;
    }
    let mut pos = skip_ws(s, after_cmd);
    let mut arity = 0usize;
    if s[pos..].starts_with("#1") {
        arity = 1;
        pos = skip_ws(s, pos + 2);
    }
    let (body, end) = read_braced(s, pos)?;
    Some((cmd.to_string(), MacroDef { arity, body }, end))
}

fn rewrite_commands(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let (cmd, after_cmd) = read_cmd_name(input, i);
            match cmd {
                "pmod" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        let inner = rewrite_commands(&arg);
                        out.push_str(r"\;(\mathrm{mod}\;");
                        out.push_str(&inner);
                        out.push(')');
                        i = end;
                        continue;
                    }
                }
                "pod" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        let inner = rewrite_commands(&arg);
                        out.push_str(r"\;(");
                        out.push_str(&inner);
                        out.push(')');
                        i = end;
                        continue;
                    }
                }
                "bra" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        let inner = rewrite_commands(&arg);
                        out.push_str(r"\langle ");
                        out.push_str(&inner);
                        out.push_str(r" \rvert ");
                        i = end;
                        continue;
                    }
                }
                "ket" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        let inner = rewrite_commands(&arg);
                        out.push_str(r"\lvert ");
                        out.push_str(&inner);
                        out.push_str(r" \rangle ");
                        i = end;
                        continue;
                    }
                }
                "braket" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        let inner = rewrite_commands(&arg).replace('|', r" \mid ");
                        out.push_str(r"\langle ");
                        out.push_str(&inner);
                        out.push_str(r" \rangle ");
                        i = end;
                        continue;
                    }
                }
                "ce" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        out.push_str(&convert_mhchem(&arg));
                        i = end;
                        continue;
                    }
                }
                "sideset" => {
                    if let Some((left, p1)) = read_arg(input, after_cmd)
                        && let Some((right, p2)) = read_arg(input, p1)
                        && let Some((op, p3)) = read_single_atom(input, p2)
                    {
                        out.push('{');
                        out.push_str(&rewrite_commands(&left));
                        out.push('}');
                        out.push_str(&op);
                        out.push('{');
                        out.push_str(&rewrite_commands(&right));
                        out.push('}');
                        i = p3;
                        continue;
                    }
                }
                "prescript" => {
                    if let Some((sup, p1)) = read_arg(input, after_cmd)
                        && let Some((sub, p2)) = read_arg(input, p1)
                        && let Some((base, p3)) = read_arg(input, p2)
                    {
                        out.push_str("{}^{");
                        out.push_str(&rewrite_commands(&sup));
                        out.push_str("}_{");
                        out.push_str(&rewrite_commands(&sub));
                        out.push_str("}{");
                        out.push_str(&rewrite_commands(&base));
                        out.push('}');
                        i = p3;
                        continue;
                    }
                }
                "fbox" => {
                    if let Some((arg, end)) = read_arg(input, after_cmd) {
                        let inner = arg.trim();
                        let stripped = inner
                            .strip_prefix('$')
                            .and_then(|s| s.strip_suffix('$'))
                            .unwrap_or(inner);
                        out.push_str(r"\boxed{");
                        out.push_str(&rewrite_commands(stripped));
                        out.push('}');
                        i = end;
                        continue;
                    }
                }
                "atop" => {
                    // Convert `{a \atop b}` via group_rules-compatible `\over` style? No, `\atop`
                    // has no bar: rewrite `\atop` when enclosed inside braces below.
                    out.push_str(r"\atop");
                    i = after_cmd;
                    continue;
                }
                _ => {
                    out.push_str(&input[i..after_cmd]);
                    i = after_cmd;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    rewrite_atop(&out)
}

/// Rewrite `{a \atop b}` (or top-level `a \atop b`) to `\genfrac{}{}{0pt}{}{a}{b}`.
fn rewrite_atop(input: &str) -> String {
    if !input.contains(r"\atop") {
        return input.to_string();
    }
    let mut out = input.to_string();

    // Iteratively replace innermost `{... \atop ...}` until none remain.
    for _ in 0..16 {
        let Some(atop_pos) = find_command(&out, "atop") else {
            break;
        };
        // Find enclosing `{` and matching `}` around `atop_pos`.
        let b = out.as_bytes();
        let mut depth = 0i32;
        let mut open = None;
        let mut k = atop_pos;
        while k > 0 {
            k -= 1;
            if b[k] == b'}' && !is_escaped(b, k) {
                depth += 1;
            } else if b[k] == b'{' && !is_escaped(b, k) {
                if depth == 0 {
                    open = Some(k);
                    break;
                }
                depth -= 1;
            }
        }
        let mut close = None;
        depth = 0;
        let mut m = atop_pos + 5;
        while m < b.len() {
            if b[m] == b'{' && !is_escaped(b, m) {
                depth += 1;
            } else if b[m] == b'}' && !is_escaped(b, m) {
                if depth == 0 {
                    close = Some(m);
                    break;
                }
                depth -= 1;
            }
            m += 1;
        }
        match (open, close) {
            (Some(o), Some(c)) => {
                let num = out[o + 1..atop_pos].trim();
                let den = out[atop_pos + 5..c].trim();
                let replacement = format!(r"\genfrac{{}}{{}}{{0pt}}{{}}{{{num}}}{{{den}}}");
                out = format!("{}{}{}", &out[..o], replacement, &out[c + 1..]);
            }
            _ => {
                let num = out[..atop_pos].trim();
                let den = out[atop_pos + 5..].trim();
                out = format!(r"\genfrac{{}}{{}}{{0pt}}{{}}{{{num}}}{{{den}}}");
                break;
            }
        }
    }
    out
}

/// Basic mhchem `\ce{...}` converter (e.g. `\ce{H2O + CO2 -> H2CO3}`).
fn convert_mhchem(spec: &str) -> String {
    let mut out = String::with_capacity(spec.len() * 2);
    let chars: Vec<char> = spec.chars().collect();
    let mut i = 0;
    let mut prev_was_element = false;

    while i < chars.len() {
        if i + 2 < chars.len() && chars[i] == '<' && chars[i + 1] == '=' && chars[i + 2] == '>' {
            out.push_str(r" \rightleftharpoons ");
            i += 3;
            prev_was_element = false;
            continue;
        }
        if i + 1 < chars.len() && chars[i] == '-' && chars[i + 1] == '>' {
            out.push_str(r" \rightarrow ");
            i += 2;
            prev_was_element = false;
            continue;
        }
        if i + 1 < chars.len() && chars[i] == '<' && chars[i + 1] == '-' {
            out.push_str(r" \leftarrow ");
            i += 2;
            prev_was_element = false;
            continue;
        }
        let c = chars[i];
        if c.is_ascii_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            out.push_str(r"\mathrm{");
            out.push_str(&word);
            out.push('}');
            prev_was_element = true;
            continue;
        }
        if c.is_ascii_digit() && prev_was_element {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let digits: String = chars[start..i].iter().collect();
            out.push_str("_{");
            out.push_str(&digits);
            out.push('}');
            prev_was_element = false;
            continue;
        }
        if c == ' ' {
            out.push(' ');
            prev_was_element = false;
        } else {
            out.push(c);
            prev_was_element = c == ')' || c == ']';
        }
        i += 1;
    }
    out
}

/// When `\left(...` is followed by `\\` inside an environment before `\right)`,
/// automatically close with `\right.` before `\\` and reopen with `\left.` on the next line.
fn balance_left_right_across_row_breaks(input: &str) -> String {
    if !input.contains(r"\left") || !input.contains(r"\\") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 32);
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut left_depth = 0usize;
    let mut env_depth = 0usize;
    let mut reopen_after_amp = 0usize;

    while i < bytes.len() {
        if reopen_after_amp > 0 && bytes[i] == b'&' {
            out.push('&');
            for _ in 0..reopen_after_amp {
                out.push_str(r"\left.");
            }
            reopen_after_amp = 0;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                if env_depth > 0 && left_depth > 0 {
                    for _ in 0..left_depth {
                        out.push_str(r"\right.");
                    }
                    out.push_str(r"\\");
                    // Peek ahead: if next non-whitespace token is `&`, reopen after `&`
                    // so `&` stays outside `\left.\right)`.
                    let next_non_ws = skip_ws(input, i + 2);
                    if bytes.get(next_non_ws) == Some(&b'&') {
                        reopen_after_amp = left_depth;
                    } else {
                        for _ in 0..left_depth {
                            out.push_str(r"\left.");
                        }
                    }
                    i += 2;
                    continue;
                }
                out.push_str(r"\\");
                i += 2;
                continue;
            }
            let (cmd, after_cmd) = read_cmd_name(input, i);
            match cmd {
                "begin" => env_depth += 1,
                "end" => env_depth = env_depth.saturating_sub(1),
                "left" => left_depth += 1,
                "right" => left_depth = left_depth.saturating_sub(1),
                _ => {}
            }
            out.push_str(&input[i..after_cmd]);
            i = after_cmd;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Wrap bare top-level `\over` / `\choose` (outside `{...}` and environments) in `{...}`.
fn wrap_top_level_infix(input: &str) -> String {
    if !input.contains(r"\over") && !input.contains(r"\choose") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut env_depth = 0usize;
    let mut has_top_infix = false;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let (cmd, after) = read_cmd_name(input, i);
                if cmd == "begin" {
                    env_depth += 1;
                } else if cmd == "end" {
                    env_depth = env_depth.saturating_sub(1);
                } else if brace_depth == 0
                    && env_depth == 0
                    && (cmd == "over" || cmd == "choose")
                {
                    has_top_infix = true;
                    break;
                }
                i = after;
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }

    if has_top_infix {
        format!("{{{input}}}")
    } else {
        input.to_string()
    }
}

/// If a formula has `\\` at depth 0 outside any `\begin{...}...\end{...}` environment,
/// wrap it in `\begin{gathered} ... \end{gathered}` (matching KaTeX/MathJax behavior).
fn wrap_top_level_row_breaks(input: &str) -> String {
    if !input.contains(r"\\") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut env_depth = 0usize;
    let mut has_top_break = false;

    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'\\' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                    if brace_depth == 0 && env_depth == 0 {
                        has_top_break = true;
                        break;
                    }
                    i += 2;
                    continue;
                }
                let (cmd, after) = read_cmd_name(input, i);
                if cmd == "begin" {
                    env_depth += 1;
                } else if cmd == "end" {
                    env_depth = env_depth.saturating_sub(1);
                }
                i = after;
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }

    if has_top_break {
        format!("\\begin{{gathered}}\n{input}\n\\end{{gathered}}")
    } else {
        input.to_string()
    }
}

// ---------------------------------------------------------------------------
// Scanning helpers
// ---------------------------------------------------------------------------

fn skip_ws(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn read_cmd_name(s: &str, backslash_pos: usize) -> (&str, usize) {
    let bytes = s.as_bytes();
    let start = backslash_pos + 1;
    if start >= bytes.len() {
        return ("", start);
    }
    if bytes[start].is_ascii_alphabetic() {
        let mut end = start + 1;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        (&s[start..end], end)
    } else {
        let ch = s[start..].chars().next().unwrap();
        (&s[start..start + ch.len_utf8()], start + ch.len_utf8())
    }
}

fn read_braced(s: &str, open_pos: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_pos) != Some(&b'{') {
        return None;
    }
    let mut depth = 1usize;
    let mut i = open_pos + 1;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b'\\' => i += if i + 1 < bytes.len() { 2 } else { 1 },
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((s[open_pos + 1..i].to_string(), i + 1));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn read_arg(s: &str, start: usize) -> Option<(String, usize)> {
    let i = skip_ws(s, start);
    let bytes = s.as_bytes();
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'{' {
        read_braced(s, i)
    } else if bytes[i] == b'\\' {
        let (_, end) = read_cmd_name(s, i);
        Some((s[i..end].to_string(), end))
    } else {
        let ch = s[i..].chars().next()?;
        Some((ch.to_string(), i + ch.len_utf8()))
    }
}

fn read_single_atom(s: &str, start: usize) -> Option<(String, usize)> {
    read_arg(s, start)
}

fn find_command(s: &str, name: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let (cmd, after) = read_cmd_name(s, i);
            if cmd == name {
                return Some(i);
            }
            i = after;
        } else {
            i += 1;
        }
    }
    None
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    let mut bs = 0;
    let mut k = idx;
    while k > 0 && bytes[k - 1] == b'\\' {
        bs += 1;
        k -= 1;
    }
    bs % 2 == 1
}
