//! wiki-remote: the wiki's MCP tools for an agent somewhere else.
//!
//! It reaches a wiki served with `wiki serve --iroh` and speaks to its `/mcp`
//! endpoint only: as a stdio MCP server (`mcp`), or one tool call at a time
//! (`tools`, `call`). The connection is Iroh's; the protocol on it is the
//! server's `moldable/http/1` (one HTTP/1.1 request on each stream).
//!
//! What this endpoint may do is the operator's to say: they pair its id
//! (`wiki device add`), or give it a pairing code (`wiki pair --text`), or a
//! capability token (`WIKI_TOKEN`).

mod http;

use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use iroh::{
    Endpoint, SecretKey,
    endpoint::{Connection, PortmapperConfig, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const ALPN: &[u8] = b"moldable/http/1";
const MAX_RESPONSE: usize = 64 * 1024 * 1024;
const DEFAULT_OPS: &str = "mcp,read,ask,embed";

const USAGE: &str = "\
wiki-remote: the wiki's MCP tools, over Iroh

  wiki-remote id                    this endpoint's id (made on first use)
  wiki-remote server TICKET         remember the server's ticket
  wiki-remote pair [CODE]           pair with a code from `wiki pair --text`
                                    (argument, $WIKI_REMOTE_PAIR, or stdin)
  wiki-remote status                whether the server answers, and as what
  wiki-remote tools [--json]        the server's tools
  wiki-remote call TOOL [K=V ...] [--json OBJECT]
                                    call one tool; prints its text
  wiki-remote mcp                   a stdio MCP server proxying the wiki's

environment:
  WIKI_REMOTE_HOME    where the key and ticket are kept (~/.config/wiki-remote)
  WIKI_REMOTE_TICKET  the server's ticket, if none is remembered
  WIKI_REMOTE_NAME    the name a pairing gives this device
  WIKI_TOKEN          a capability token to present, instead of pairing
";

// ------------------------------------------------------------------ state

fn home() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("WIKI_REMOTE_HOME") {
        return Ok(PathBuf::from(d));
    }
    if let Some(d) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(d).join("wiki-remote"));
    }
    let h = std::env::var_os("HOME").ok_or_else(|| anyhow!("set WIKI_REMOTE_HOME or HOME"))?;
    Ok(PathBuf::from(h).join(".config").join("wiki-remote"))
}

/// Write a file only its owner can read.
fn write_private(path: &PathBuf, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).with_context(|| format!("cannot write {}", path.display()))?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// This endpoint's secret key: read, or made and kept on first use.
fn secret_key() -> Result<SecretKey> {
    let path = home()?.join("key");
    if path.exists() {
        let bytes = unhex(&fs::read_to_string(&path)?)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .ok_or_else(|| anyhow!("{} is not a key (64 hexadecimal characters)", path.display()))?;
        Ok(SecretKey::from_bytes(&bytes))
    } else {
        let key = SecretKey::generate();
        write_private(&path, &hex(&key.to_bytes()))?;
        Ok(key)
    }
}

fn ticket() -> Result<EndpointTicket> {
    let path = home()?.join("server");
    let text = if path.exists() {
        fs::read_to_string(&path)?
    } else {
        std::env::var("WIKI_REMOTE_TICKET").map_err(|_| {
            anyhow!("no server yet: `wiki-remote server TICKET`, `wiki-remote pair`, or set WIKI_REMOTE_TICKET")
        })?
    };
    parse_ticket(&text)
}

fn parse_ticket(text: &str) -> Result<EndpointTicket> {
    EndpointTicket::from_str(text.trim()).map_err(|e| anyhow!("not a server ticket: {e}"))
}

fn device_name() -> String {
    std::env::var("WIKI_REMOTE_NAME").unwrap_or_else(|_| "cloud agent".to_string())
}

/// What to tell the operator when the server does not know this endpoint.
fn how_to_pair(id: &str) -> String {
    format!(
        "this endpoint is not paired with the wiki. Ask its operator to run, on the wiki's machine:\n\n  \
         bin/wiki device add {id} --allow {DEFAULT_OPS} --name \"{}\"\n\n\
         (or to give a pairing code from `bin/wiki pair --allow {DEFAULT_OPS} --text`, \
         through $WIKI_REMOTE_PAIR and not through the conversation: it is a credential)",
        device_name()
    )
}

// ------------------------------------------------------------- the server

/// A connection to the wiki, made when first asked for and again when lost.
struct Wiki {
    endpoint: Endpoint,
    ticket: EndpointTicket,
    token: Option<String>,
    conn: Option<Connection>,
}

impl Wiki {
    async fn open() -> Result<Self> {
        Self::open_to(ticket()?).await
    }

    async fn open_to(ticket: EndpointTicket) -> Result<Self> {
        // It only dials out: no router is asked for a mapping on its behalf.
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(secret_key()?)
            .portmapper_config(PortmapperConfig::Disabled)
            .bind()
            .await
            .map_err(|e| anyhow!("cannot start an Iroh endpoint: {e}"))?;
        let token = std::env::var("WIKI_TOKEN").ok().filter(|t| !t.trim().is_empty());
        Ok(Self { endpoint, ticket, token, conn: None })
    }

    fn id(&self) -> String {
        self.endpoint.id().to_string()
    }

    async fn connection(&mut self) -> Result<Connection> {
        if let Some(c) = &self.conn {
            if c.close_reason().is_none() {
                return Ok(c.clone());
            }
        }
        let addr = self.ticket.endpoint_addr().clone();
        let conn = tokio::time::timeout(Duration::from_secs(45), self.endpoint.connect(addr, ALPN))
            .await
            .map_err(|_| anyhow!("the wiki did not answer in 45 seconds: is `wiki serve --iroh` running, and may this machine reach Iroh's relays?"))?
            .map_err(|e| anyhow!("cannot reach the wiki: {e}"))?;
        self.conn = Some(conn.clone());
        Ok(conn)
    }

    /// One request, on a stream of its own.
    async fn request(&mut self, method: &str, path: &str, bearer: Option<&str>, body: &[u8]) -> Result<http::Response> {
        let bearer = bearer.or(self.token.as_deref()).map(str::to_owned);
        let bytes = http::request(method, path, bearer.as_deref(), body);
        let mut last = None;
        for _ in 0..2 {
            let conn = self.connection().await?;
            match exchange(&conn, &bytes).await {
                Ok(raw) => return http::parse_response(&raw),
                Err(e) => {
                    // a connection that went away while idle: dial once more
                    self.conn = None;
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap())
    }

    /// One JSON-RPC message (or batch) to `/mcp` -> its answer, if it has one.
    async fn mcp(&mut self, message: &Value) -> Result<Option<Value>> {
        let resp = self.request("POST", "/mcp", None, message.to_string().as_bytes()).await?;
        match resp.status {
            200 => Ok(Some(serde_json::from_slice(&resp.body).context("the wiki's answer is not JSON")?)),
            202 | 204 => Ok(None),
            403 if resp.text().contains("not paired") => bail!(how_to_pair(&self.id())),
            s => bail!("the wiki answered {s}: {}", resp.text().trim()),
        }
    }

    /// A call that expects a result.
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let answer = self
            .mcp(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .await?
            .ok_or_else(|| anyhow!("the wiki gave no answer to {method}"))?;
        if let Some(err) = answer.get("error") {
            bail!("{}", err.get("message").and_then(Value::as_str).unwrap_or("error"));
        }
        Ok(answer.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn close(self) {
        if let Some(c) = &self.conn {
            c.close(0u32.into(), b"done");
        }
        self.endpoint.close().await;
    }
}

async fn exchange(conn: &Connection, request: &[u8]) -> Result<Vec<u8>> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| anyhow!("connection lost: {e}"))?;
    send.write_all(request).await.map_err(|e| anyhow!("connection lost: {e}"))?;
    send.finish().map_err(|e| anyhow!("connection lost: {e}"))?;
    recv.read_to_end(MAX_RESPONSE).await.map_err(|e| anyhow!("no answer: {e}"))
}

// --------------------------------------------------------------- commands

fn cmd_id() -> Result<()> {
    println!("{}", secret_key()?.public());
    Ok(())
}

fn cmd_server(args: &[String]) -> Result<()> {
    let text = args.first().ok_or_else(|| anyhow!("usage: wiki-remote server TICKET"))?;
    let t = parse_ticket(text)?;
    write_private(&home()?.join("server"), &format!("{t}\n"))?;
    println!("server: {}", t.endpoint_addr().id);
    Ok(())
}

/// A pairing code: the JSON `wiki pair --text` prints, `{"ticket": …, "pair": …}`.
fn parse_code(text: &str) -> Result<(EndpointTicket, String)> {
    let v: Value = serde_json::from_str(text.trim()).map_err(|_| anyhow!("not a pairing code (the text `wiki pair --text` prints)"))?;
    let ticket = v.get("ticket").and_then(Value::as_str).ok_or_else(|| anyhow!("the pairing code names no server"))?;
    let pair = v.get("pair").and_then(Value::as_str).ok_or_else(|| anyhow!("the pairing code holds no pairing token"))?;
    Ok((parse_ticket(ticket)?, pair.to_string()))
}

async fn cmd_pair(args: &[String]) -> Result<()> {
    let text = match args.first() {
        Some(a) => a.clone(),
        None => match std::env::var("WIKI_REMOTE_PAIR") {
            Ok(t) if !t.trim().is_empty() => t,
            _ => {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s
            }
        },
    };
    let (ticket, pair) = parse_code(&text)?;
    write_private(&home()?.join("server"), &format!("{ticket}\n"))?;
    let mut wiki = Wiki::open_to(ticket).await?;
    let body = json!({"name": device_name()}).to_string();
    let resp = wiki.request("POST", "/api/pair", Some(&pair), body.as_bytes()).await?;
    wiki.close().await;
    if resp.status != 200 {
        bail!("not paired ({}): {}", resp.status, resp.text().trim());
    }
    let v: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    let ops = v.get("ops").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "));
    println!("paired as \"{}\"{}", v.get("name").and_then(Value::as_str).unwrap_or("device"), ops.map(|o| format!(": {o}")).unwrap_or_default());
    Ok(())
}

async fn cmd_status() -> Result<()> {
    let id = secret_key()?.public().to_string();
    println!("endpoint: {id}");
    let ticket = match ticket() {
        Ok(t) => t,
        Err(e) => {
            println!("server:   none ({e})");
            return Ok(());
        }
    };
    println!("server:   {}", ticket.endpoint_addr().id);
    let mut wiki = Wiki::open_to(ticket).await?;
    let out = wiki.rpc("tools/list", json!({})).await;
    wiki.close().await;
    let tools = out?;
    let names: Vec<&str> = tools.get("tools").and_then(Value::as_array).map(|a| a.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).collect()).unwrap_or_default();
    println!("tools:    {}", names.join(", "));
    Ok(())
}

async fn cmd_tools(args: &[String]) -> Result<()> {
    let mut wiki = Wiki::open().await?;
    let out = wiki.rpc("tools/list", json!({})).await;
    wiki.close().await;
    let tools = out?;
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&tools)?);
        return Ok(());
    }
    for t in tools.get("tools").and_then(Value::as_array).into_iter().flatten() {
        println!("{}", t.get("name").and_then(Value::as_str).unwrap_or("?"));
        if let Some(d) = t.get("description").and_then(Value::as_str) {
            println!("    {d}");
        }
        let schema = t.get("inputSchema");
        let required: Vec<&str> = schema.and_then(|s| s.get("required")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        for (name, p) in schema.and_then(|s| s.get("properties")).and_then(Value::as_object).into_iter().flatten() {
            println!(
                "    {name}{} ({}) {}",
                if required.contains(&name.as_str()) { "" } else { "?" },
                p.get("type").and_then(Value::as_str).unwrap_or("any"),
                p.get("description").and_then(Value::as_str).unwrap_or("")
            );
        }
        println!();
    }
    Ok(())
}

/// `K=V` arguments as a JSON object: a value that reads as JSON (a number, true,
/// an array) is that, and anything else is the text itself.
fn tool_arguments(args: &[String]) -> Result<Value> {
    let mut out = serde_json::Map::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--json" {
            let text = args.get(i + 1).ok_or_else(|| anyhow!("--json takes an object"))?;
            match serde_json::from_str::<Value>(text)? {
                Value::Object(m) => out.extend(m),
                _ => bail!("--json takes an object"),
            }
            i += 2;
            continue;
        }
        let (k, v) = args[i].split_once('=').ok_or_else(|| anyhow!("an argument is NAME=VALUE: {}", args[i]))?;
        let value = serde_json::from_str::<Value>(v).ok().filter(|j| !j.is_string()).unwrap_or_else(|| Value::String(v.to_string()));
        out.insert(k.to_string(), value);
        i += 1;
    }
    Ok(Value::Object(out))
}

/// Prints the tool's text; false if the tool said it failed.
async fn cmd_call(args: &[String]) -> Result<bool> {
    let name = args.first().ok_or_else(|| anyhow!("usage: wiki-remote call TOOL [K=V ...] [--json OBJECT]"))?;
    let arguments = tool_arguments(&args[1..])?;
    let mut wiki = Wiki::open().await?;
    let out = wiki.rpc("tools/call", json!({"name": name, "arguments": arguments})).await;
    wiki.close().await;
    let result = out?;
    let mut any = false;
    for c in result.get("content").and_then(Value::as_array).into_iter().flatten() {
        if let Some(t) = c.get("text").and_then(Value::as_str) {
            println!("{t}");
            any = true;
        }
    }
    if !any {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(!result.get("isError").and_then(Value::as_bool).unwrap_or(false))
}

/// The JSON-RPC error a failed request is answered with, for each id it asked under.
fn rpc_errors(message: &Value, text: &str) -> Option<Value> {
    let one = |m: &Value| m.get("id").filter(|id| !id.is_null()).map(|id| json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": text}}));
    match message {
        Value::Array(ms) => {
            let errs: Vec<Value> = ms.iter().filter_map(one).collect();
            (!errs.is_empty()).then_some(Value::Array(errs))
        }
        m => one(m),
    }
}

/// A stdio MCP server: each line read is sent to the wiki, each answer written back.
async fn cmd_mcp() -> Result<()> {
    let mut wiki = Wiki::open().await?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})),
            Ok(message) => match wiki.mcp(&message).await {
                Ok(a) => a,
                Err(e) => rpc_errors(&message, &e.to_string()),
            },
        };
        if let Some(a) = answer {
            out.write_all(format!("{a}\n").as_bytes()).await?;
            out.flush().await?;
        }
    }
    wiki.close().await;
    Ok(())
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let done = match args.first().map(String::as_str) {
        Some("id") => cmd_id().map(|_| true),
        Some("server") => cmd_server(rest).map(|_| true),
        Some("pair") => cmd_pair(rest).await.map(|_| true),
        Some("status") => cmd_status().await.map(|_| true),
        Some("tools") => cmd_tools(rest).await.map(|_| true),
        Some("call") => cmd_call(rest).await,
        Some("mcp") => cmd_mcp().await.map(|_| true),
        Some("help" | "--help" | "-h") | None => {
            print!("{USAGE}");
            Ok(true)
        }
        Some(other) => Err(anyhow!("no such command: {other}\n\n{USAGE}")),
    };
    match done {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("wiki-remote: {e}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hex_round_trips() {
        let bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(unhex(&hex(&bytes)), Some(bytes));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn a_key_shows_as_the_id_the_server_expects() {
        // `wiki device add` takes 64 lower-case hexadecimal characters
        let id = SecretKey::from_bytes(&[7u8; 32]).public().to_string();
        assert_eq!(id.len(), 64);
        assert!(id.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
    }

    #[test]
    fn arguments_are_json_where_they_read_as_json() {
        let v = tool_arguments(&strings(&["query=usury and justice", "limit=5", "deep=true", "ref=42abc", "--json", r#"{"refs":["a","b"]}"#])).unwrap();
        assert_eq!(v, json!({"query": "usury and justice", "limit": 5, "deep": true, "ref": "42abc", "refs": ["a", "b"]}));
        // text that happens to be a quoted JSON string stays as it was typed
        assert_eq!(tool_arguments(&strings(&[r#"q="x""#])).unwrap(), json!({"q": "\"x\""}));
        assert!(tool_arguments(&strings(&["noequals"])).is_err());
        assert!(tool_arguments(&strings(&["--json", "[1]"])).is_err());
    }

    #[test]
    fn a_failed_request_answers_every_id_and_no_notification() {
        let req = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"});
        assert_eq!(rpc_errors(&req, "x").unwrap()["id"], 3);
        assert_eq!(rpc_errors(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), "x"), None);
        let batch = json!([req, {"jsonrpc": "2.0", "method": "notifications/x"}]);
        assert_eq!(rpc_errors(&batch, "x").unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_pairing_code_must_hold_both_parts() {
        assert!(parse_code("nonsense").is_err());
        assert!(parse_code(r#"{"ticket":"x"}"#).is_err());
        assert!(parse_code(r#"{"pair":"x"}"#).is_err());
        // a ticket that is not one is refused before anything is dialled
        assert!(parse_code(r#"{"ticket":"not-a-ticket","pair":"p"}"#).is_err());
    }

    #[test]
    fn the_operators_instruction_names_this_endpoint() {
        let text = how_to_pair("abc123");
        assert!(text.contains("bin/wiki device add abc123 --allow mcp,read,ask,embed"));
    }
}
