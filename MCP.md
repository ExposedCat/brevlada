# Brevlada MCP Server

Brevlada includes a built-in [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server giving AI agents full access to your GNOME Online Accounts email: reading, searching, threading, attachments, sending (`To`, `Cc`, `Bcc`), replying, forwarding, drafts, archiving, moving, copying, deleting, folder management, calendar RSVPs, and unsubscribing.

It supports two transports:

1. **Local HTTP server (Streamable HTTP, recommended)** — opt-in toggle in **Settings -> MCP server**, runs inside Brevlada's background service on `127.0.0.1` (default port `38471`, customizable) and publishes a machine-readable discovery file (`mcp.json`) so AI agents can configure themselves automatically.
2. **Stdio subprocess** — launched on demand by an MCP client (`flatpak run com.chipichapa.Brevlada --mcp` or `brevlada --mcp`) with no open port.

## Prerequisites

- **GNOME Online Accounts** configured with at least one IMAP/SMTP email account (GNOME Settings -> Online Accounts).
- **Brevlada** installed as a Flatpak or built natively from source (see [BUILDING.txt](BUILDING.txt)).

## Quick Start (Zero-Config for Agents)

1. Open **Brevlada -> Main menu -> Settings -> MCP server**.
2. Turn on **Enable MCP server** (opt-in; off by default).
3. Keep **Start automatically** enabled (starts the HTTP MCP server whenever Brevlada launches, including headless login startup when **General -> Keep checking when the window is closed** and **Start at login** are on).
4. Optionally change **Port** (default `38471`).
5. Click the copy icon next to **Agent setup prompt** (or tell your AI agent to read `MCP.md` / `mcp.json` and connect Brevlada MCP).

## Auto-Discovery (`mcp.json`)

Whenever Brevlada starts or you toggle/change the port in **Settings -> MCP server**, Brevlada writes a JSON connection file:

- **Flatpak**: `~/.var/app/com.chipichapa.Brevlada/data/brevlada/mcp.json`
- **Native**: `~/.local/share/brevlada/mcp.json` (or `$XDG_DATA_HOME/brevlada/mcp.json`)

You can also print it directly from the CLI without opening a window:

```bash
flatpak run com.chipichapa.Brevlada --mcp-info
# or native:
brevlada --mcp-info
```

Example `mcp.json`:

```json
{
  "running": true,
  "transport": "streamable-http",
  "url": "http://127.0.0.1:38471/mcp",
  "host": "127.0.0.1",
  "port": 38471,
  "pid": 12345,
  "version": "0.1.0",
  "stdio": {
    "flatpak": ["flatpak", "run", "com.chipichapa.Brevlada", "--mcp"],
    "native": ["brevlada", "--mcp"]
  }
}
```

### Instructions for AI Agents (Self-Setup)

When a user asks you to connect or set up Brevlada email MCP:

1. Read the discovery file (check Flatpak first, then native):
   - `~/.var/app/com.chipichapa.Brevlada/data/brevlada/mcp.json`
   - `~/.local/share/brevlada/mcp.json`
   (Or run `flatpak run com.chipichapa.Brevlada --mcp-info` / `brevlada --mcp-info`.)
2. If `"running": true`:
   - Optionally verify health with `GET http://127.0.0.1:<port>/health`.
   - Register a **Streamable HTTP** MCP server named `brevlada` pointing to `"url"` (e.g. `http://127.0.0.1:38471/mcp`).
3. If `"running": false` (the user has not enabled the HTTP server in Settings -> MCP server):
   - Either ask the user to enable **Settings -> MCP server -> Enable MCP server**, or register the **stdio** transport using `"stdio.flatpak"` (if `flatpak info com.chipichapa.Brevlada` succeeds) or `"stdio.native"`.
4. After registering, call `list_accounts` to confirm access.

## Client Configuration Examples

### HTTP (Streamable HTTP)

Replace `38471` with your configured port from `mcp.json` if customized.

#### Claude Code

```bash
claude mcp add --transport http brevlada http://127.0.0.1:38471/mcp
```

#### Codex CLI (`~/.codex/config.toml`)

```toml
[mcp_servers.brevlada]
url = "http://127.0.0.1:38471/mcp"
```

#### Cursor / VS Code / Generic MCP JSON

```json
{
  "mcpServers": {
    "brevlada": {
      "type": "http",
      "url": "http://127.0.0.1:38471/mcp"
    }
  }
}
```

### Stdio (On-Demand, No Background Port)

#### Claude Code

```bash
# Flatpak
claude mcp add brevlada -- flatpak run com.chipichapa.Brevlada --mcp

# Native
claude mcp add brevlada -- brevlada --mcp
```

#### Codex CLI

```bash
# Flatpak
codex mcp add brevlada -- flatpak run com.chipichapa.Brevlada --mcp
```

#### Claude Desktop / Cursor / Generic MCP JSON

```json
{
  "mcpServers": {
    "brevlada": {
      "command": "flatpak",
      "args": ["run", "com.chipichapa.Brevlada", "--mcp"]
    }
  }
}
```

For native installs, use `"command": "brevlada"` and `"args": ["--mcp"]`.

## Quick Verification

### HTTP

```bash
curl -s http://127.0.0.1:38471/health

curl -s http://127.0.0.1:38471/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_accounts","arguments":{}}}'
```

### Stdio

```bash
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_accounts","arguments":{}}}' \
  | flatpak run com.chipichapa.Brevlada --mcp
```

## Available Tools

When only one email account is configured in GNOME Online Accounts, the `account` parameter is optional on every tool. When multiple accounts exist, pass `account` (the email address returned by `list_accounts`).

All recipient fields (`to`, `cc`, `bcc`, `extra_cc`) accept either a comma-separated string (`"a@example.com, b@example.com"`) or an array of strings (`["a@example.com", "b@example.com"]`).

### Accounts & Folders

| Tool | Description |
| --- | --- |
| `list_accounts` | List configured GNOME Online Accounts, SMTP send capability, custom archive folder, and folders with unread mail. |
| `list_folders` | List folders with special-use roles (`inbox`, `sent`, `drafts`, `archive`, `trash`, `spam`, `all`), cached stats, and optional live IMAP counts (`include_counts: true`). |
| `sync_folder` | Sync a folder from IMAP into Brevlada's local SQLite cache (uses CONDSTORE incremental sync when supported). |
| `manage_folder` | Create, rename, or delete an IMAP folder (`action`: `create`, `rename`, `delete`). |

### Reading & Searching

| Tool | Description |
| --- | --- |
| `list_messages` | List messages in a folder newest-first with pagination (`limit`, `offset`) and filters (`unread_only`, `flagged_only`, `has_attachments`, `from`, `since`, `before`). Syncs new headers by default (`sync: true`). |
| `search_messages` | Search emails across one or all accounts/folders by `query`, `from`, `to`, `subject`, `unread_only`, `flagged_only`, `has_attachments`, `since`, `before`. Uses fast local cache by default (`source: "cache"`) or live server `UID SEARCH` (`source: "imap"`). |
| `read_message` | Read full headers, clean text body (with automatic HTML-to-text fallback), attachment metadata, and structured calendar/ticket/parcel/receipt/unsubscribe cards. Fetches from IMAP if not yet cached. Set `include_html: true` for raw HTML and `mark_read: true` to mark read. |
| `read_thread` | Read an entire conversation thread chronologically across folders starting from any message UID. |
| `get_attachment` | Download an attachment by its 0-based `index` from `read_message`. Returns UTF-8 text (for text/JSON/XML/CSV/SVG) or base64 inline (up to 4 MB), and/or writes it to `save_path`. |

### Sending, Replying, Forwarding & Drafts

| Tool | Description |
| --- | --- |
| `send_email` | Send an email via SMTP with `to`, `cc`, `bcc`, `subject`, `text` and/or `html`, optional `in_reply_to`/`references`, and `attachments`. |
| `reply_email` | Reply or Reply-All (`reply_all: true`) to a message by `(account, folder, uid)` with automatic recipient resolution, `In-Reply-To`/`References` headers, optional quoted original (`quote_original: true`), `cc`/`extra_cc`/`bcc`, and attachments. Marks the original `\Answered`. |
| `forward_email` | Forward a message by `(account, folder, uid)` with optional original attachments (`include_attachments: true`) and extra attachments. |
| `save_draft` | Create a new draft or replace an existing draft (`replace_uid`) in the account's IMAP Drafts folder. |
| `send_draft` | Send an existing IMAP draft via SMTP (preserving its attachments) and delete it from Drafts. |
| `delete_draft` | Delete a draft from the account's IMAP Drafts folder. |

### Organizing & Moderation

| Tool | Description |
| --- | --- |
| `archive_messages` | Archive messages by `uids` or by `sender` address in a folder, honoring the account's configured archive folder. |
| `delete_messages` | Delete messages by `uids` or by `sender`. Moves to Trash by default; permanently expunges when `permanent: true` or when already in Trash. |
| `move_messages` | Move messages to `destination` folder by `uids` or by `sender`. |
| `copy_messages` | Copy messages by `uids` to `destination` folder without removing them from the source folder. |
| `mark_messages` | Apply `read`, `unread`, `star`, `unstar`, `spam`, `unspam`, or `restore` (Trash -> INBOX) by `uids` or `sender`. |

### Calendar & Subscriptions

| Tool | Description |
| --- | --- |
| `reply_calendar_invite` | Send an iCalendar RSVP (`accepted`, `tentative`, or `declined`) for an invitation in a message. |
| `unsubscribe` | Unsubscribe from a mailing list message via RFC 8058 one-click HTTP POST, `mailto:` SMTP, or return the web unsubscribe URL. |

## Attachments in Flatpak Sandbox

The Flatpak sandbox restricts filesystem access to `~/Downloads/Brevlada` for security. When running Brevlada via Flatpak:

- **Reading attachments**: `get_attachment` returns text or base64 content directly over MCP without needing filesystem access, or saves into `~/Downloads/Brevlada`.
- **Sending attachments**: pass inline `{ "filename": "report.pdf", "content_base64": "...", "mime_type": "application/pdf" }` (works everywhere regardless of sandbox), or place files in `~/Downloads/Brevlada` and pass `path`.

## Security Notes

- **Opt-in & localhost-only**: the HTTP MCP server is disabled by default, binds strictly to `127.0.0.1`, and validates `Host` and `Origin` headers to block DNS rebinding and browser CSRF attacks.
- **Credentials never leave GNOME Online Accounts**: OAuth2 tokens and IMAP/SMTP passwords are fetched over the session D-Bus at runtime and are never returned to MCP clients.
- **Full mail access**: enabling MCP gives connected agents full read/write/send/delete access to configured mail accounts. Configure tool approval prompts in your MCP client for sending and destructive actions if desired.
- **BCC privacy**: `bcc` recipients are delivered at the SMTP `RCPT TO` envelope layer and are never written into message headers.
