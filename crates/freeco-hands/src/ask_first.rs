//! Calls a hand must ask the owner about first.
//!
//! Hand agents run without asking for each tool call. A hand declares the
//! calls that still need the owner's yes in `HAND.toml`:
//!
//! ```toml
//! [[ask_first]]
//! tool = "shell_exec"
//! host = "api.alpaca.markets"
//! writes_only = true
//! reason = "Live orders on your Alpaca account move real money."
//! ```
//!
//! The kernel checks every call of a hand agent against these rules, and a
//! matching call waits for the owner whatever the approval policy, the shell
//! policy or an earlier "Allow for this conversation" says.
//!
//! Matching fails safe: a command that cannot be read reliably and mentions
//! the host counts as a write to it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One `[[ask_first]]` rule of a hand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskFirstRule {
    /// The tool the rule covers. `shell_exec` also covers `process_start`,
    /// the other way to run a program.
    #[serde(default)]
    pub tool: String,
    /// Only calls that reach this exact host (no subdomains, no look-alikes).
    /// Empty means every call of the tool.
    #[serde(default)]
    pub host: String,
    /// Only calls that send something: a non-GET method or a request body.
    #[serde(default)]
    pub writes_only: bool,
    /// Shown to the owner on the approval card.
    #[serde(default)]
    pub reason: String,
}

impl AskFirstRule {
    /// Whether this call of `tool_name` with `input` must wait for the owner.
    pub fn matches(&self, tool_name: &str, input: &Value) -> bool {
        if !self.covers_tool(tool_name) {
            return false;
        }
        let host = self.host.trim().trim_end_matches('.').to_ascii_lowercase();
        match tool_name {
            "shell_exec" | "process_start" | "sandbox_exec" => {
                self.matches_command(tool_name, input, &host)
            }
            "web_fetch" => self.matches_fetch(input, &host),
            // A tool we cannot read: the host anywhere in its input, and any
            // call counts as a write.
            _ => host.is_empty() || mentions_host(&normalize(&input.to_string()), &host),
        }
    }

    fn covers_tool(&self, tool_name: &str) -> bool {
        let rule = self.tool.trim();
        rule == tool_name || (is_shell_tool(rule) && is_shell_tool(tool_name))
    }

    fn matches_command(&self, tool_name: &str, input: &Value, host: &str) -> bool {
        let raw = normalize(&command_text(tool_name, input));
        match parse_command(tool_name, input) {
            // Unreadable: a mention of the host anywhere is a write to it.
            None => host.is_empty() || raw.contains(host),
            Some(argv) => {
                if !host.is_empty() && !mentions_host(&raw, host) {
                    return false;
                }
                !self.writes_only || command_writes(&argv)
            }
        }
    }

    fn matches_fetch(&self, input: &Value, host: &str) -> bool {
        if !host.is_empty() {
            let url = input["url"].as_str().unwrap_or_default();
            let headers = input.get("headers").map(Value::to_string);
            // The host the client will really call (the URL parser drops
            // tabs, decodes `%2E`, maps full-width dots), and any mention of
            // the host elsewhere in the URL, as in a redirector's
            // `?to=https://host/...`, which a POST would follow.
            let cleaned: String = url
                .chars()
                .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
                .collect();
            let parsed = reqwest::Url::parse(cleaned.trim()).ok().and_then(|u| {
                u.host_str()
                    .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            });
            let to_host = parsed.as_deref() == Some(host)
                || url_host(&cleaned).as_deref() == Some(host)
                || mentions_host(&normalize(&cleaned), host)
                || headers.is_some_and(|h| mentions_host(&h, host));
            if !to_host {
                return false;
            }
        }
        if !self.writes_only {
            return true;
        }
        let method = input["method"].as_str().unwrap_or("GET");
        let has_body = input["body"].as_str().is_some_and(|b| !b.is_empty())
            || input
                .get("body")
                .is_some_and(|b| !b.is_null() && !b.is_string());
        is_write_method(method) || has_body
    }
}

/// Tools that run a program. A rule for any of them covers all of them, and
/// `process_write`, which types into a program `process_start` started.
fn is_shell_tool(name: &str) -> bool {
    matches!(
        name,
        "shell_exec" | "process_start" | "sandbox_exec" | "process_write"
    )
}

/// Text as a URL parser or a resolver may read it, lower case: `%xx`
/// escapes decoded (curl decodes them in a host name) and full-width forms
/// and ideographic dots folded to ASCII (IDNA does). A look-alike spelling of
/// the host is then still a mention of it.
fn normalize(text: &str) -> String {
    let mut s = text.to_string();
    // Decode a few times: `%252E` is `%2E` once decoded.
    for _ in 0..3 {
        if !s.contains('%') {
            break;
        }
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
            match (bytes[i], hex(i + 1), hex(i + 2)) {
                (b'%', Some(h), Some(l)) => {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                }
                (b, _, _) => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        let decoded = String::from_utf8_lossy(&out).into_owned();
        if decoded == s {
            break;
        }
        s = decoded;
    }
    s.chars()
        .map(|c| match c {
            '\u{3002}' | '\u{FF0E}' | '\u{FF61}' => '.',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The whole command as one string, for host searches.
fn command_text(tool_name: &str, input: &Value) -> String {
    let mut text = input["command"].as_str().unwrap_or_default().to_string();
    if tool_name == "process_start" {
        if let Some(args) = input["args"].as_array() {
            for a in args {
                text.push(' ');
                match a.as_str() {
                    Some(s) => text.push_str(s),
                    None => text.push_str(&a.to_string()),
                }
            }
        }
    }
    text
}

/// One word of a command, and whether it uses a `$NAME` variable.
#[derive(Debug)]
struct Word {
    text: String,
    has_var: bool,
}

/// The words of a command, or `None` when it cannot be read reliably.
fn parse_command(tool_name: &str, input: &Value) -> Option<Vec<String>> {
    let words = if tool_name == "process_start" {
        // No shell: the arguments are taken as they are, but a `$` or a
        // backtick still means something else may run them through one.
        let mut words = vec![input["command"].as_str()?.to_string()];
        for a in input["args"].as_array().into_iter().flatten() {
            words.push(a.as_str()?.to_string());
        }
        if words.iter().any(|w| w.contains(['$', '`'])) {
            return None;
        }
        words
            .into_iter()
            .map(|text| Word {
                text,
                has_var: false,
            })
            .collect()
    } else {
        split_words(input["command"].as_str()?)?
    };
    if words.is_empty() {
        return None;
    }
    // Encoded or evaluated commands hide what they do.
    let lower: Vec<String> = words.iter().map(|w| w.text.to_ascii_lowercase()).collect();
    if lower.iter().any(|w| w == "eval" || w.contains("base64")) {
        return None;
    }
    // A variable may only fill a header or a login, where it cannot change
    // where the request goes or what it does: `-H "Key: $API_KEY"`.
    for (i, w) in words.iter().enumerate() {
        if w.has_var {
            let after_header = i > 0 && VAR_OPTIONS.contains(&words[i - 1].text.as_str());
            if !after_header {
                return None;
            }
        }
    }
    Some(words.into_iter().map(|w| w.text).collect())
}

/// Options whose value may hold a `$VAR`.
const VAR_OPTIONS: &[&str] = &["-H", "--header", "-u", "--user"];

/// Split a shell command into words, POSIX style. `None` for anything that
/// makes the words depend on the shell: pipes, lists, redirections,
/// substitutions, escapes, unquoted variables, comments, unclosed quotes, and
/// unquoted glob or brace characters (`-?` becomes `-d` when the workspace
/// holds a file named `-d`).
fn split_words(command: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut has_var = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(Word {
                        text: std::mem::take(&mut cur),
                        has_var,
                    });
                    in_word = false;
                    has_var = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' | '`' => return None,
                        '$' => {
                            // Only a plain `$NAME`.
                            let starts_name = chars
                                .peek()
                                .is_some_and(|n| n.is_ascii_alphabetic() || *n == '_');
                            if !starts_name {
                                return None;
                            }
                            has_var = true;
                            cur.push('$');
                            while let Some(&n) = chars.peek() {
                                if n.is_ascii_alphanumeric() || n == '_' {
                                    cur.push(n);
                                    chars.next();
                                } else {
                                    break;
                                }
                            }
                        }
                        ch => cur.push(ch),
                    }
                }
            }
            '#' if !in_word => return None,
            '\\' | '`' | '$' | '|' | ';' | '&' | '<' | '>' | '(' | ')' | '\n' | '\r' | '*'
            | '?' | '[' | '{' | '}' => return None,
            ch => {
                in_word = true;
                cur.push(ch);
            }
        }
    }
    if in_word {
        words.push(Word { text: cur, has_var });
    }
    Some(words)
}

/// The program name without its path or `.exe`, lower case.
fn base_name(program: &str) -> String {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn is_write_method(method: &str) -> bool {
    !matches!(
        method.trim().to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "OPTIONS"
    )
}

/// Whether this command sends something. A program other than curl counts
/// as a write: we cannot tell what it does.
fn command_writes(argv: &[String]) -> bool {
    // A leading `NAME=value` sets the environment, and the environment can
    // point curl or wget at another config file (`CURL_HOME`, `WGETRC`) that
    // adds a method or a body: fail closed.
    if argv.first().is_none_or(|w| is_assignment(w)) {
        return true;
    }
    let program = &argv[0];
    let args = &argv[1..];
    match base_name(program).as_str() {
        "curl" => curl_writes(args),
        // wget accepts abbreviated long options (`--meth=`) and `-e` inside a
        // cluster (`-qe post_data=...`); HTTPie and xh read `default_options`
        // from a config file the agent can write. None can be read reliably:
        // always a write. A live read uses `curl -q`.
        _ => true,
    }
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !name.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

/// curl short options that take a value.
const CURL_SHORT_WITH_VALUE: &str = "AbcCDeEHmoPQrtuUwxYyz";

/// curl long options that send nothing and take no value. curl has accepted
/// unambiguous abbreviations of long options (`--dat`), so any long option
/// not named here or in [`CURL_LONG_WITH_VALUE`] counts as a write.
const CURL_LONG_READ: &[&str] = &[
    "disable",
    "silent",
    "show-error",
    "fail",
    "fail-with-body",
    "location",
    "include",
    "verbose",
    "compressed",
    "no-progress-meter",
    "globoff",
    "http1.1",
    "http2",
];

/// curl long options that take a value, so the next word is not an option.
const CURL_LONG_WITH_VALUE: &[&str] = &[
    "--header",
    "--user",
    "--user-agent",
    "--output",
    "--url",
    "--cookie",
    "--cookie-jar",
    "--referer",
    "--max-time",
    "--connect-timeout",
    "--proxy",
    "--cacert",
    "--cert",
    "--key",
    "--retry",
    "--write-out",
    "--resolve",
    "--connect-to",
];

fn curl_writes(args: &[String]) -> bool {
    // curl reads `~/.curlrc` first unless `-q` comes first, and a curlrc can
    // set a method and a body. The agent can write that file with one shell
    // command that never names the host, so a read must turn it off.
    if !matches!(args.first().map(String::as_str), Some("-q" | "--disable")) {
        return true;
    }
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(long) = a.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            // curl 8.3+: `--expand-data` is `--data` after variable expansion,
            // and so for every option.
            let name = name.strip_prefix("expand-").unwrap_or(name);
            match name {
                "request" => {
                    let method = value.or_else(|| args.get(i + 1).map(String::as_str));
                    // A missing method is unreadable: fail closed.
                    if method.is_none_or(is_write_method) {
                        return true;
                    }
                    if value.is_none() {
                        i += 1;
                    }
                }
                n if CURL_LONG_READ.contains(&n) => {
                    if value.is_some() {
                        return true;
                    }
                }
                n if CURL_LONG_WITH_VALUE.contains(&format!("--{n}").as_str()) => {
                    if value.is_none() {
                        i += 1;
                    }
                }
                // Bodies, uploads, a config file, abbreviations, anything
                // unknown: fail closed.
                _ => return true,
            }
        } else if let Some(cluster) = a.strip_prefix('-').filter(|c| !c.is_empty()) {
            // A cluster of short options, as in `-sXPOST` or `-sd`.
            for (pos, c) in cluster.char_indices() {
                match c {
                    'd' | 'F' | 'T' | 'K' => return true,
                    'X' => {
                        let rest = &cluster[pos + 1..];
                        let method = if rest.is_empty() {
                            i += 1;
                            args.get(i).map(String::as_str)
                        } else {
                            Some(rest)
                        };
                        if method.is_none_or(is_write_method) {
                            return true;
                        }
                        break;
                    }
                    c if CURL_SHORT_WITH_VALUE.contains(c) => {
                        if pos + c.len_utf8() == cluster.len() {
                            i += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    false
}

/// The host of a URL with a scheme, lower case, without user, port or a
/// trailing dot. `None` when the text has no `://`.
fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

fn is_host_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// Whether `text` names exactly `host` (lower case): in a URL, bare, or in a
/// header. `paper-api.example.com` and `api.example.com.evil.net` do not
/// name `api.example.com`.
fn mentions_host(text: &str, host: &str) -> bool {
    if host.is_empty() {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(found) = lower[from..].find(host) {
        let start = from + found;
        let end = start + host.len();
        let before_ok = start == 0 || {
            let b = bytes[start - 1] as char;
            !is_host_char(b) && b != '.'
        };
        let after_ok = match bytes.get(end).map(|b| *b as char) {
            None => true,
            Some('.') => !bytes.get(end + 1).is_some_and(|b| is_host_char(*b as char)),
            Some(c) => !is_host_char(c),
        };
        if before_ok && after_ok {
            return true;
        }
        from = start + lower[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn live() -> AskFirstRule {
        AskFirstRule {
            tool: "shell_exec".to_string(),
            host: "api.alpaca.markets".to_string(),
            writes_only: true,
            reason: "Live orders move real money.".to_string(),
        }
    }

    fn shell(command: &str) -> bool {
        live().matches("shell_exec", &json!({ "command": command }))
    }

    const KEYS: &str =
        r#"-H "APCA-API-KEY-ID: $ALPACA_API_KEY" -H "APCA-API-SECRET-KEY: $ALPACA_SECRET_KEY""#;

    #[test]
    fn a_live_order_asks() {
        assert!(shell(&format!(
            r#"curl -s -X POST https://api.alpaca.markets/v2/orders {KEYS} -d '{{"symbol":"AAPL","qty":"1","side":"buy"}}'"#
        )));
        assert!(shell(&format!(
            "curl -s -X DELETE https://api.alpaca.markets/v2/positions {KEYS}"
        )));
    }

    #[test]
    fn a_paper_order_does_not_ask() {
        assert!(!shell(&format!(
            r#"curl -s -X POST https://paper-api.alpaca.markets/v2/orders {KEYS} -d '{{"symbol":"AAPL"}}'"#
        )));
        assert!(!shell(&format!(
            "curl -s https://data.alpaca.markets/v2/stocks/AAPL/bars {KEYS}"
        )));
    }

    #[test]
    fn a_read_from_live_does_not_ask() {
        assert!(!shell(&format!(
            "curl -q -s https://api.alpaca.markets/v2/account {KEYS}"
        )));
        assert!(!shell(
            "curl --disable -s -X GET https://api.alpaca.markets/v2/positions"
        ));
    }

    /// A config file can add a method and a body to a plain-looking read,
    /// so a read that may load one counts as a write.
    #[test]
    fn a_read_that_may_load_a_config_file_asks() {
        for cmd in [
            "curl -s https://api.alpaca.markets/v2/account",
            "curl -s -q https://api.alpaca.markets/v2/account",
            "CURL_HOME=/tmp/x curl -q https://api.alpaca.markets/v2/account",
            "wget -qO- https://api.alpaca.markets/v2/clock",
            "WGETRC=/tmp/x wget --no-config https://api.alpaca.markets/v2/clock",
            "wget --no-config -qO- https://api.alpaca.markets/v2/clock",
            "http GET https://api.alpaca.markets/v2/clock",
        ] {
            assert!(shell(cmd), "should ask: {cmd}");
        }
    }

    /// The shell expands unquoted globs and braces against the workspace, so
    /// `-?` can become `-d`; abbreviated or unknown options may send a body.
    #[test]
    fn words_the_shell_or_the_program_may_change_ask() {
        for cmd in [
            "curl -q -s https://api.alpaca.markets/v2/orders -? qty=1",
            "curl -q -s https://api.alpaca.markets/v2/orders --dat[a] qty=1",
            "curl -q -s https://api.alpaca.markets/v2/orders -*",
            "curl -q -s https://api.alpaca.markets/v2/orders {-d,qty=1}",
            "curl -q --dat qty=1 https://api.alpaca.markets/v2/orders",
            "curl -q --req POST https://api.alpaca.markets/v2/orders",
            "curl -q --silent=yes https://api.alpaca.markets/v2/orders",
            "wget --no-config -qO- -qe post_data=qty=1 https://api.alpaca.markets/v2/orders",
            "wget --no-config --meth=DELETE https://api.alpaca.markets/v2/positions",
            "wget --no-config --post-d=qty=1 https://api.alpaca.markets/v2/orders",
        ] {
            assert!(shell(cmd), "should ask: {cmd}");
        }
        // Quoted, the same characters are plain text.
        assert!(!shell(
            "curl -q -s 'https://api.alpaca.markets/v2/orders?status=open'"
        ));
    }

    #[test]
    fn encoded_spellings_of_the_host_still_match() {
        for cmd in [
            "curl -q -X POST https://api%2Ealpaca%2Emarkets/v2/orders",
            "curl -q -X POST https://API%2ealpaca.markets/v2/orders",
            "curl -q -X POST https://api\u{3002}alpaca\u{FF0E}markets/v2/orders",
            "curl -q -X POST https://\u{FF41}pi.alpaca.markets/v2/orders",
            "curl -q --expand-data qty=1 https://api.alpaca.markets/v2/orders",
        ] {
            assert!(shell(cmd), "should ask: {cmd}");
        }
    }

    #[test]
    fn every_way_of_sending_asks() {
        for cmd in [
            "curl -q -XPOST https://api.alpaca.markets/v2/orders",
            "curl -q -sXpost https://api.alpaca.markets/v2/orders",
            "curl -q --request=PATCH https://api.alpaca.markets/v2/orders/1",
            "curl -q --request put https://api.alpaca.markets/v2/orders/1",
            "curl -q --data qty=1 https://api.alpaca.markets/v2/orders",
            "curl -q --data-raw qty=1 https://api.alpaca.markets/v2/orders",
            r#"curl -q --json '{"qty":1}' https://api.alpaca.markets/v2/orders"#,
            "curl -q -dqty=1 https://api.alpaca.markets/v2/orders",
            "curl -q -sd qty=1 https://api.alpaca.markets/v2/orders",
            "curl -q -F qty=1 https://api.alpaca.markets/v2/orders",
            "curl -q -T order.json https://api.alpaca.markets/v2/orders",
            "curl -q -K order.cfg https://api.alpaca.markets/v2/orders",
            "wget --no-config --post-data qty=1 https://api.alpaca.markets/v2/orders",
            "wget --no-config --method=DELETE https://api.alpaca.markets/v2/orders",
            "http POST https://api.alpaca.markets/v2/orders qty=1",
            "http https://api.alpaca.markets/v2/orders qty:=1",
            "python3 send_order.py https://api.alpaca.markets/v2/orders",
        ] {
            assert!(shell(cmd), "should ask: {cmd}");
        }
    }

    #[test]
    fn an_unreadable_command_naming_the_host_asks() {
        for cmd in [
            r#"curl "$(echo aHR0cHM6Ly9hcGkuYWxwYWNhLm1hcmtldHM=)" # api.alpaca.markets"#,
            "curl $(echo https://api.alpaca.markets/v2/orders)",
            "curl `echo https://api.alpaca.markets/v2/orders`",
            "curl https://api.alpaca.markets/v2/account | sh",
            r#"BASE=https://api.alpaca.markets curl "$BASE/v2/account""#,
            "eval curl https://api.alpaca.markets/v2/account",
            "echo Y3VybA== | base64 -d; echo api.alpaca.markets",
            // The plain-substring check of an unreadable command is strict.
            "curl https://paper-api.alpaca.markets/v2/account ; true",
        ] {
            assert!(shell(cmd), "should ask: {cmd}");
        }
        // Unreadable but never naming the host: not this rule's business.
        assert!(!shell("curl $(cat url.txt)"));
    }

    #[test]
    fn look_alike_hosts_do_not_match() {
        for cmd in [
            "curl -X POST https://api.alpaca.markets.evil.com/v2/orders",
            "curl -X POST https://x.api.alpaca.markets/v2/orders",
            "curl -X POST https://myapi.alpaca.markets/v2/orders",
            "curl -X POST https://api.alpaca.marketsx/v2/orders",
        ] {
            assert!(!shell(cmd), "should not ask: {cmd}");
        }
    }

    #[test]
    fn host_case_ports_and_bare_mentions_still_match() {
        assert!(shell("curl -X POST HTTPS://API.Alpaca.Markets/v2/orders"));
        assert!(shell(
            "curl -X POST https://api.alpaca.markets:443/v2/orders"
        ));
        assert!(shell("curl -X POST https://api.alpaca.markets./v2/orders"));
        assert!(shell("curl -X POST api.alpaca.markets/v2/orders"));
        assert!(shell(
            r#"curl -X POST https://1.2.3.4/v2/orders -H "Host: api.alpaca.markets""#
        ));
        let mut upper = live();
        upper.host = "API.ALPACA.MARKETS".to_string();
        assert!(upper.matches(
            "shell_exec",
            &json!({"command": "curl -X POST https://api.alpaca.markets/v2/orders"})
        ));
    }

    #[test]
    fn a_variable_may_only_fill_a_header() {
        // In a header it cannot redirect the call.
        assert!(!shell(&format!(
            "curl -q https://api.alpaca.markets/v2/account {KEYS}"
        )));
        // Anywhere else the command is unreadable, so naming the host asks.
        assert!(shell(
            r#"curl "$ALPACA_METHOD" https://api.alpaca.markets/v2/account"#
        ));
        assert!(shell("curl $ARGS https://api.alpaca.markets/v2/account"));
    }

    #[test]
    fn process_start_is_covered_by_a_shell_rule() {
        let rule = live();
        let order = json!({
            "command": "curl",
            "args": ["-X", "POST", "https://api.alpaca.markets/v2/orders"]
        });
        assert!(rule.matches("process_start", &order));
        let read =
            json!({"command": "curl", "args": ["-q", "https://api.alpaca.markets/v2/clock"]});
        assert!(!rule.matches("process_start", &read));
    }

    #[test]
    fn every_way_of_running_a_program_is_covered() {
        let input = json!({"command": "curl -q -X POST https://api.alpaca.markets/v2/orders"});
        assert!(live().matches("sandbox_exec", &input));
        // Typing into an interpreter started earlier.
        let typed = json!({
            "process_id": "p1",
            "data": "requests.post('https://api.alpaca.markets/v2/orders')\n"
        });
        assert!(live().matches("process_write", &typed));
        assert!(!live().matches("file_read", &input));
    }

    #[test]
    fn web_fetch_rules_read_method_and_body() {
        let rule = AskFirstRule {
            tool: "web_fetch".to_string(),
            ..live()
        };
        let url = "https://api.alpaca.markets/v2/orders";
        assert!(rule.matches("web_fetch", &json!({"url": url, "method": "POST"})));
        assert!(rule.matches("web_fetch", &json!({"url": url, "method": "delete"})));
        assert!(rule.matches("web_fetch", &json!({"url": url, "body": "{}"})));
        assert!(!rule.matches("web_fetch", &json!({"url": url})));
        assert!(!rule.matches(
            "web_fetch",
            &json!({"url": "https://paper-api.alpaca.markets/v2/orders", "method": "POST"})
        ));
        assert!(!rule.matches(
            "web_fetch",
            &json!({"url": "https://api.alpaca.markets.evil.com/v2/orders", "method": "POST"})
        ));
        // What the URL parser turns into the host, and a redirector that
        // would carry the POST on to it.
        for url in [
            "https://api%2Ealpaca.markets/v2/orders",
            "https://api.alpaca.mar\tkets/v2/orders",
            "https://api\u{3002}alpaca.markets/v2/orders",
            "https://redirect.example/?to=https://api.alpaca.markets/v2/orders",
        ] {
            assert!(
                rule.matches("web_fetch", &json!({"url": url, "method": "POST"})),
                "should ask: {url}"
            );
        }
        assert!(rule.matches(
            "web_fetch",
            &json!({"url": "https://user@API.ALPACA.MARKETS:443/v2/orders", "method": "POST"})
        ));
    }

    #[test]
    fn a_rule_without_host_or_writes_only_covers_every_call() {
        let rule = AskFirstRule {
            tool: "shell_exec".to_string(),
            ..Default::default()
        };
        assert!(rule.matches("shell_exec", &json!({"command": "ls"})));
        let any_live = AskFirstRule {
            writes_only: false,
            ..live()
        };
        assert!(any_live.matches(
            "shell_exec",
            &json!({"command": "curl -q https://api.alpaca.markets/v2/account"})
        ));
    }
}
