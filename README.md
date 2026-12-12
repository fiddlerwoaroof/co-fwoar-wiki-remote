# wiki-remote

The wiki's MCP tools for an agent that runs somewhere else — a cloud coding agent, a
container, another machine. It reaches a wiki served with `wiki serve --iroh`, over
[Iroh](https://iroh.computer), and speaks to the wiki's `/mcp` endpoint and nothing else:

- `wiki-remote mcp` — a stdio MCP server that proxies the wiki's;
- `wiki-remote tools`, `wiki-remote call TOOL …` — the same tools from a shell.

It holds no token of its own. Its key makes an endpoint id; the wiki's operator says what
that endpoint may do, and can take it away again.

**If you are an agent setting this up, follow [AGENT-SETUP.md](AGENT-SETUP.md).**

## Build

Rust 1.91 or later (Iroh needs it).

```sh
cargo build --release          # target/release/wiki-remote
cargo install --path .         # or: onto PATH
nix build                      # or: with the flake here
```

## Commands

```
wiki-remote id                    this endpoint's id (made on first use)
wiki-remote server TICKET         remember the server's ticket
wiki-remote pair [CODE]           pair with a code from `wiki pair --text`
wiki-remote status                whether the server answers, and as what
wiki-remote tools [--json]        the server's tools
wiki-remote call TOOL [K=V ...] [--json OBJECT]
wiki-remote mcp                   a stdio MCP server proxying the wiki's
```

`call` prints the tool's text. An argument's value is JSON where it reads as JSON (`limit=5`,
`deep=true`) and text otherwise; `--json '{"…": …}'` gives an object outright. It exits 1 if
the tool reports an error, 2 if the wiki could not be asked.

| Variable | |
|---|---|
| `WIKI_REMOTE_HOME` | where the key and the ticket are kept (default `~/.config/wiki-remote`) |
| `WIKI_REMOTE_TICKET` | the server's ticket, if none has been remembered |
| `WIKI_REMOTE_PAIR` | a pairing code for `pair` |
| `WIKI_REMOTE_NAME` | the name a pairing gives this device (default `cloud agent`) |
| `WIKI_TOKEN` | a capability token to present, instead of pairing |

## For the wiki's operator

The server must be running with Iroh: `bin/wiki serve --iroh`. Three ways to let an
endpoint in, the first needing no credential to pass through anyone's hands:

1. **By its id.** The agent tells you its id (`wiki-remote id`); you run

   ```sh
   bin/wiki device add <id> --allow mcp,read,ask,embed --name "cloud agent"
   ```

   and give it the server's ticket, `bin/wiki device ticket` — an address, not a
   credential — in its instructions or as `WIKI_REMOTE_TICKET`.
2. **By a pairing code.** `bin/wiki pair --allow mcp,read,ask,embed --text` prints a code
   good once, for ten minutes, holding the ticket too. It is a credential: put it in the
   agent's environment as a secret (`WIKI_REMOTE_PAIR`), not in a conversation.
3. **By a token.** `bin/wiki cap mint --allow mcp,read,ask,embed` as the secret `WIKI_TOKEN`.
   The device is then not in the registry: revoke the token to end it.

What each operation opens: `mcp` reaches the endpoint, `read` reads pages and the graph,
`ask` allows `ask_wiki`, `embed` semantic search. Narrow with a token's other caveats as for
any capability. `bin/wiki device list` shows who is paired; `device remove <id>` ends it.

## The network

The tool only dials out and asks no router for a port mapping. It needs to reach Iroh's
relays (HTTPS) and, for a direct path, UDP. An environment that allows only named hosts must
allow the relay the server's ticket names and Iroh's discovery; where that cannot be done the
tool cannot connect, and says so after 45 seconds.

## Protocol

ALPN `moldable/http/1`: each request is one HTTP/1.1 request on a bidirectional stream of
its own, the client finishing its side when the request is written, the server answering and
finishing its own. The server knows a paired endpoint by its id and gives its request that
endpoint's capability; an endpoint it does not know reaches only `POST /api/pair`.
