use serde_json::{Value, json};

pub fn tools() -> Vec<Value> {
    vec![
        tool(
            "list_accounts",
            "List all email accounts configured in GNOME Online Accounts, including SMTP send availability and custom archive folder settings.",
            json!({
                "type": "object",
                "properties": {}
            }),
            annotations(true, false, true, false),
        ),
        tool(
            "list_folders",
            "List folders for an email account with special-use roles (inbox, sent, drafts, archive, trash, spam, all), cached/unread stats, and optional live IMAP message counts.",
            json!({
                "type": "object",
                "properties": {
                    "account": account_prop(),
                    "sync": { "type": "boolean", "description": "Query IMAP server for current folders (default true; false uses local cache only)." },
                    "include_counts": { "type": "boolean", "description": "Fetch live IMAP total and unread counts for each folder via STATUS (default false)." }
                }
            }),
            annotations(true, false, true, true),
        ),
        tool(
            "sync_folder",
            "Synchronize a folder from IMAP into Brevlada's local SQLite cache using CONDSTORE incremental sync when supported.",
            json!({
                "type": "object",
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "max_new_headers": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum number of new message headers to fetch in one sync (default 100)." }
                }
            }),
            annotations(false, false, true, true),
        ),
        tool(
            "list_messages",
            "List messages in a folder sorted newest-first with pagination and filters. Syncs new headers from IMAP by default.",
            json!({
                "type": "object",
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Max messages to return (default 30)." },
                    "offset": { "type": "integer", "minimum": 0, "description": "Number of messages to skip for pagination (default 0)." },
                    "unread_only": { "type": "boolean", "description": "Return only unread messages." },
                    "flagged_only": { "type": "boolean", "description": "Return only starred/flagged messages." },
                    "has_attachments": { "type": "boolean", "description": "Return only messages with attachments." },
                    "from": { "type": "string", "description": "Filter by sender substring." },
                    "since": { "type": "string", "description": "Filter messages on or after ISO-8601 date/timestamp (e.g. '2026-12-01' or '2026-12-01T10:00:00Z')." },
                    "before": { "type": "string", "description": "Filter messages on or before ISO-8601 date/timestamp." },
                    "sync": { "type": "boolean", "description": "Sync folder from IMAP before listing (default true)." }
                }
            }),
            annotations(true, false, true, true),
        ),
        tool(
            "search_messages",
            "Search emails by text, sender, recipient, subject, flags, attachments, or date range. Uses fast local cache across all accounts/folders by default, or live IMAP server search when source='imap'.",
            json!({
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Optional account email; omit in cache mode to search all configured accounts." },
                    "folder": { "type": "string", "description": "Optional folder name; omit in cache mode to search all cached folders (defaults to 'INBOX' in imap mode)." },
                    "query": { "type": "string", "description": "Free-text search across subject, headers, and body." },
                    "from": { "type": "string", "description": "Filter by From / Reply-To." },
                    "to": { "type": "string", "description": "Filter by To / Cc." },
                    "subject": { "type": "string", "description": "Filter by subject substring." },
                    "unread_only": { "type": "boolean", "description": "Match only unread messages." },
                    "flagged_only": { "type": "boolean", "description": "Match only starred/flagged messages." },
                    "has_attachments": { "type": "boolean", "description": "Match only messages with attachments (cache mode)." },
                    "since": { "type": "string", "description": "Messages on or after ISO-8601 date/timestamp." },
                    "before": { "type": "string", "description": "Messages on or before ISO-8601 date/timestamp." },
                    "source": { "type": "string", "enum": ["cache", "imap"], "description": "Search backend: 'cache' (default, fast across accounts/folders) or 'imap' (live IMAP UID SEARCH in one account and folder)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Max results (default 30)." },
                    "offset": { "type": "integer", "minimum": 0, "description": "Pagination offset (default 0)." }
                }
            }),
            annotations(true, false, true, true),
        ),
        tool(
            "read_message",
            "Read a full email by (account, folder, uid), fetching its body from IMAP if not cached. Returns headers, clean text body, attachment metadata, and structured calendar/ticket/parcel/receipt/unsubscribe details.",
            json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "Message UID." },
                    "mark_read": { "type": "boolean", "description": "Mark the message as read on the server (default false)." },
                    "include_html": { "type": "boolean", "description": "Include raw HTML body in the response (default false)." }
                }
            }),
            annotations(false, false, true, true),
        ),
        tool(
            "read_thread",
            "Read an entire conversation thread chronologically across folders starting from a message UID.",
            json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder of the anchor message (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "UID of any message in the thread." },
                    "load_bodies": { "type": "boolean", "description": "Fetch missing message bodies from IMAP (default true)." },
                    "include_html": { "type": "boolean", "description": "Include raw HTML bodies (default false)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum messages to return from the thread (default 20)." }
                }
            }),
            annotations(true, false, true, true),
        ),
        tool(
            "get_attachment",
            "Download an email attachment by its 0-based index from read_message. Can return UTF-8 text or base64 content inline and/or save to disk.",
            json!({
                "type": "object",
                "required": ["uid", "index"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "Message UID." },
                    "index": { "type": "integer", "minimum": 0, "description": "0-based attachment index from read_message." },
                    "save_path": { "type": "string", "description": "Optional file path to save the attachment. In Flatpak, ~/Downloads/Brevlada is writable." },
                    "return_content": { "type": "boolean", "description": "Return attachment content inline as UTF-8 text (for text files) or base64 (default true when save_path is omitted)." }
                }
            }),
            annotations(true, false, true, true),
        ),
        tool(
            "send_email",
            "Send an email via SMTP with To, Cc, Bcc, plain text and/or HTML body, optional threading headers, and file or base64 attachments.",
            json!({
                "type": "object",
                "required": ["subject"],
                "properties": {
                    "account": account_prop(),
                    "to": recipients_prop("Primary recipient(s): comma-separated string or array of email addresses."),
                    "cc": recipients_prop("Carbon copy recipient(s): comma-separated string or array."),
                    "bcc": recipients_prop("Blind carbon copy recipient(s): comma-separated string or array (never written to message headers)."),
                    "subject": { "type": "string", "description": "Email subject line." },
                    "text": { "type": "string", "description": "Plain text body (auto-derived from html if omitted)." },
                    "html": { "type": "string", "description": "Optional HTML body (sent as multipart/alternative)." },
                    "in_reply_to": { "type": "string", "description": "Optional parent Message-ID for threading." },
                    "references": { "type": "array", "items": { "type": "string" }, "description": "Optional list of referenced Message-IDs." },
                    "attachments": attachments_prop()
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "reply_email",
            "Reply or Reply-All to an existing message with automatic Reply-To/From/Cc resolution, In-Reply-To/References threading headers, and optional quoted original text.",
            json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder containing the original message (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "UID of the message to reply to." },
                    "reply_all": { "type": "boolean", "description": "Reply to all recipients and Cc (default false)." },
                    "text": { "type": "string", "description": "Plain text reply body." },
                    "html": { "type": "string", "description": "Optional HTML reply body." },
                    "quote_original": { "type": "boolean", "description": "Append quoted original message below reply (default true)." },
                    "to": recipients_prop("Optional override for To recipients."),
                    "cc": recipients_prop("Optional override for Cc recipients."),
                    "extra_cc": recipients_prop("Optional additional Cc recipients to merge with automatic Cc."),
                    "bcc": recipients_prop("Optional Bcc recipients."),
                    "subject": { "type": "string", "description": "Optional subject override (defaults to 'Re: <original subject>')." },
                    "attachments": attachments_prop()
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "forward_email",
            "Forward an existing email to new recipients, optionally including the original message's attachments and additional attachments.",
            json!({
                "type": "object",
                "required": ["uid", "to"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder containing the original message (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "UID of the message to forward." },
                    "to": recipients_prop("Forward recipient(s): comma-separated string or array."),
                    "cc": recipients_prop("Optional Cc recipient(s)."),
                    "bcc": recipients_prop("Optional Bcc recipient(s)."),
                    "text": { "type": "string", "description": "Optional note prepended before the forwarded message." },
                    "html": { "type": "string", "description": "Optional HTML note prepended before the forwarded message." },
                    "subject": { "type": "string", "description": "Optional subject override (defaults to 'Fwd: <original subject>')." },
                    "include_attachments": { "type": "boolean", "description": "Include attachments from the original message (default true)." },
                    "attachments": attachments_prop()
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "save_draft",
            "Save a new draft or replace an existing draft in the account's IMAP Drafts folder.",
            json!({
                "type": "object",
                "properties": {
                    "account": account_prop(),
                    "to": recipients_prop("Recipient(s)."),
                    "cc": recipients_prop("Cc recipient(s)."),
                    "subject": { "type": "string", "description": "Draft subject." },
                    "text": { "type": "string", "description": "Plain text body." },
                    "html": { "type": "string", "description": "Optional HTML body." },
                    "in_reply_to": { "type": "string", "description": "Optional In-Reply-To Message-ID." },
                    "references": { "type": "array", "items": { "type": "string" }, "description": "Optional referenced Message-IDs." },
                    "attachments": attachments_prop(),
                    "replace_uid": { "type": "integer", "minimum": 1, "description": "Optional UID of an existing draft in Drafts to replace." },
                    "drafts_folder": { "type": "string", "description": "Optional Drafts folder name when replacing an existing draft." }
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "send_draft",
            "Send an existing IMAP draft via SMTP (preserving its attachments) and delete the draft from Drafts.",
            json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Drafts folder name (auto-detected if omitted)." },
                    "uid": { "type": "integer", "minimum": 1, "description": "UID of the draft to send." },
                    "bcc": recipients_prop("Optional Bcc recipient(s) to include when sending.")
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "delete_draft",
            "Delete a draft from the account's Drafts folder.",
            json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Drafts folder name (auto-detected if omitted)." },
                    "uid": { "type": "integer", "minimum": 1, "description": "UID of the draft to delete." }
                }
            }),
            annotations(false, true, true, true),
        ),
        tool(
            "archive_messages",
            "Archive messages by UIDs or by sender email address in a folder, honoring the account's configured archive folder.",
            json!({
                "type": "object",
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Source folder (default 'INBOX')." },
                    "uids": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "List of message UIDs to archive." },
                    "sender": { "type": "string", "description": "Archive all messages from this sender email address in the folder." }
                }
            }),
            annotations(false, false, true, true),
        ),
        tool(
            "delete_messages",
            "Delete messages by UIDs or by sender email address. Moves to Trash by default; permanently expunges when permanent=true or when already in Trash.",
            json!({
                "type": "object",
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Source folder (default 'INBOX')." },
                    "uids": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "List of message UIDs to delete." },
                    "sender": { "type": "string", "description": "Delete all messages from this sender email address in the folder." },
                    "permanent": { "type": "boolean", "description": "Permanently expunge messages via IMAP UID EXPUNGE instead of moving to Trash (default false)." }
                }
            }),
            annotations(false, true, true, true),
        ),
        tool(
            "move_messages",
            "Move messages between folders by UIDs or by sender email address.",
            json!({
                "type": "object",
                "required": ["destination"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Source folder (default 'INBOX')." },
                    "destination": { "type": "string", "description": "Exact destination folder name from list_folders." },
                    "uids": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "List of message UIDs to move." },
                    "sender": { "type": "string", "description": "Move all messages from this sender email address in the folder." }
                }
            }),
            annotations(false, false, true, true),
        ),
        tool(
            "copy_messages",
            "Copy messages by UIDs from one folder to another without removing them from the source folder.",
            json!({
                "type": "object",
                "required": ["destination", "uids"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Source folder (default 'INBOX')." },
                    "destination": { "type": "string", "description": "Exact destination folder name from list_folders." },
                    "uids": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "List of message UIDs to copy." }
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "mark_messages",
            "Update flags or spam/trash state on messages by UIDs or sender: read, unread, star, unstar, spam, unspam, or restore (from Trash to INBOX).",
            json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "action": { "type": "string", "enum": ["read", "unread", "star", "unstar", "spam", "unspam", "restore"], "description": "Action to apply." },
                    "uids": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "description": "List of message UIDs." },
                    "sender": { "type": "string", "description": "Apply to all messages from this sender email address in the folder." }
                }
            }),
            annotations(false, false, true, true),
        ),
        tool(
            "manage_folder",
            "Create, rename, or delete an IMAP folder.",
            json!({
                "type": "object",
                "required": ["action", "folder"],
                "properties": {
                    "account": account_prop(),
                    "action": { "type": "string", "enum": ["create", "rename", "delete"], "description": "Folder operation." },
                    "folder": { "type": "string", "description": "Folder name to create, rename, or delete." },
                    "new_name": { "type": "string", "description": "New folder name (required when action='rename')." }
                }
            }),
            annotations(false, true, false, true),
        ),
        tool(
            "reply_calendar_invite",
            "Send an iCalendar RSVP reply (accepted, tentative, or declined) to a calendar invitation found in an email.",
            json!({
                "type": "object",
                "required": ["uid", "response"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "Message UID containing the calendar invitation." },
                    "response": { "type": "string", "enum": ["accepted", "tentative", "declined"], "description": "RSVP status to send to the organizer." },
                    "event_index": { "type": "integer", "minimum": 0, "description": "0-based index into calendar_events (default 0)." }
                }
            }),
            annotations(false, false, false, true),
        ),
        tool(
            "unsubscribe",
            "Unsubscribe from a mailing list message using RFC 8058 one-click HTTP POST, mailto SMTP, or return the web unsubscribe URL.",
            json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "account": account_prop(),
                    "folder": { "type": "string", "description": "Folder name (default 'INBOX')." },
                    "uid": { "type": "integer", "minimum": 1, "description": "Message UID." }
                }
            }),
            annotations(false, false, true, true),
        ),
    ]
}

fn tool(name: &str, description: &str, input_schema: Value, annotations: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
        "annotations": annotations
    })
}

fn annotations(read_only: bool, destructive: bool, idempotent: bool, open_world: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world
    })
}

fn account_prop() -> Value {
    json!({
        "type": "string",
        "description": "Account email address (optional when only one account is configured)."
    })
}

fn recipients_prop(description: &str) -> Value {
    json!({
        "oneOf": [
            { "type": "string" },
            { "type": "array", "items": { "type": "string" } }
        ],
        "description": description
    })
}

fn attachments_prop() -> Value {
    json!({
        "type": "array",
        "description": "Optional attachments provided either by local file path or inline base64 content.",
        "items": {
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Local file path to read and attach." },
                "filename": { "type": "string", "description": "Filename (required with content_base64; optional override with path)." },
                "content_base64": { "type": "string", "description": "Base64-encoded file bytes (works inside Flatpak sandbox too)." },
                "mime_type": { "type": "string", "description": "MIME type (e.g. 'application/pdf'; guessed from filename if omitted)." }
            }
        }
    })
}
