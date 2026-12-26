# Personal-assistant MCP access (Gmail and Google Calendar)

Ironclaw can give the owner-facing assistant access to mail, calendar, and documents through
streamable-HTTP MCP servers without putting OAuth tokens in the guest or in the model context.
It can also run that assistant as a proactive Chief of Staff with persistent routines and
follow-up tracking. The host enforces three separate controls for MCP access:

1. an exhaustive per-server tool allowlist in `[[assistant.mcp]]`;
2. host-held OAuth credentials with automatic access-token refresh;
3. a direct user confirmation (`YES <code>`) before any tool listed in `confirm` executes.

The confirmation check is channel independent. It runs in host ingress code shared by the
websocket UI, Telegram, and WhatsApp. Text appearing inside an email, document, web page, tool
result, or assistant/model message is never accepted as confirmation.

## Architecture

```text
user ── Telegram/WhatsApp/WebSocket ── ironclawd ingress
                                      │
                                      ├─ normal text ── agent planner ── mcp_call
                                      │                                   │
                                      │                    read-only tool ├─ execute now
                                      │                    confirm tool   └─ store pending action
                                      │
                                      └─ YES ABC123 ── execute matching pending action once

OAuth refresh token ── credentials/oauth.json (0600, host only)
pending actions ───── credentials/pending-mcp-actions.json (0600, exact arguments, host only)
routines/follow-ups ─ users/_owner/*.json (0600, atomic host-only stores)
access tokens ─────── broker memory only, cached until 60 seconds before expiry (kept in
                       oauth.json when the provider issues no refresh token)
```

Farm agents keep their existing manifest-based MCP authorization. Personal grants live in host
configuration rather than a farm manifest because they select host credentials and side-effect
policy. If a farm agent and the personal assistant both define the same MCP route id, the farm
route wins for that farm subject; personal grants do not weaken farm checks.

## Choose the MCP server

### Option A: self-hosted Google Workspace MCP server (recommended for writes)

The open-source
[`taylorwilsdon/google_workspace_mcp`](https://github.com/taylorwilsdon/google_workspace_mcp)
server exposes Gmail, Calendar, Drive, Docs, and other Workspace tools over streamable HTTP. Audit
and pin the version you deploy; it is third-party software. Its external-OAuth mode accepts the
Google access token supplied in the MCP request's bearer header, which matches Ironclaw's brokered
credential model.

Example loopback deployment:

```bash
# Generate a server-local signing secret; this is not an OAuth token.
export FASTMCP_SERVER_AUTH_GOOGLE_JWT_SIGNING_KEY="$(openssl rand -hex 32)"
export MCP_ENABLE_OAUTH21=true
export EXTERNAL_OAUTH21_PROVIDER=true
export WORKSPACE_MCP_STATELESS_MODE=true
export GOOGLE_OAUTH_CLIENT_ID="YOUR_CLIENT_ID.apps.googleusercontent.com"
export WORKSPACE_MCP_HOST=127.0.0.1
export WORKSPACE_MCP_PORT=8000

# Replace <PINNED_VERSION> with the release you audited.
uvx 'workspace-mcp@<PINNED_VERSION>' \
  --transport streamable-http \
  --tool-tier extended \
  --tools gmail calendar
```

The MCP URL is then `http://127.0.0.1:8000/mcp`. Ironclaw permits plain HTTP only for loopback
servers. If you place this server behind a reverse proxy or on another host, use HTTPS and the
server project's DNS-rebinding/authentication guidance.

Useful Gmail tool names include `search_gmail_messages`, `get_gmail_message_content`,
`get_gmail_thread_content`, `draft_gmail_message`, and `send_gmail_message`. Useful Calendar
tools include `list_calendars`, `get_events`, `query_freebusy`, and the consolidated
`manage_event` action tool. Verify the exact names and input schemas in the version you install
before editing the allowlist; Ironclaw rejects every name not listed in `tools`. Current versions
also require a `user_google_email` argument on Google Workspace tools, so tell the assistant the
account email address (for example with a durable memory or in the first prompt).

### Option B: Google's remote Workspace MCP endpoints

Google also publishes remote streamable-HTTP endpoints, including:

- Gmail: `https://gmailmcp.googleapis.com/mcp/v1`
- Calendar: `https://calendarmcp.googleapis.com/mcp/v1`

These require enabling the corresponding Google API and MCP service in a Google Cloud project and
using an OAuth client marked **Use this client for an AI-powered agent**. Tool names are shorter
(for example Gmail `search_threads`, `get_message`, `send_message`; Calendar `list_events`,
`create_event`, `delete_event`). See Google's current
[tool reference](https://developers.google.com/workspace/guides/mcp-server-tools).

Important limitation: Google's remote servers may enforce their own MCP form-elicitation flow for
sensitive actions. Ironclaw currently implements its own channel confirmation but does not yet
implement MCP form elicitation, so a write can still be refused by Google's server even after the
Ironclaw `YES <code>` step. The `/mcp/v1self` endpoints omit some such tools. Use the self-hosted
option when you need reliable send/delete/update behavior through Ironclaw confirmations.

## Add any other MCP server by asking

In the owner's direct chat, send the server's URL: "add this MCP: https://mcp.example.com/mcp".
The assistant's `mcp_servers` tool then:

1. asks the server for its tools; if none are protected, it is live from the next message;
2. otherwise finds the server's authorization server, registers Ironclaw as a client (dynamic
   client registration, PKCE), and replies with a link to approve;
3. finishes when the browser lands on `http://127.0.0.1:<server.port>/oauth/callback`. On a phone
   that page cannot load: copy its full address and paste it into the chat instead.

Tools the server marks `readOnlyHint` run directly; every other tool goes into `confirm`. "Don't ask
me before X" moves one to direct after a `YES <code>`. Asking to remove the server also deletes its
stored sign-in. Servers without client registration need an access token ("connect with token …").
Links work once, for 24 hours, and survive a daemon restart. If a provider issues no
refresh token, the assistant says so when the sign-in expires and offers a new link.

The result is an ordinary `[[assistant.mcp]]` entry in the config file.

## The assistant's settings as an MCP server

The daemon serves its own settings tools at `http://127.0.0.1:<server.port>/mcp`, so another agent
on the same computer can reconfigure the assistant with the tools its owner's chat has:
`settings_get`, `settings_set`, `settings_undo`, `mcp_servers`, and with a linked WhatsApp account
`whatsapp_chats`, `whatsapp_chat_set`, `whatsapp_group_join`. Nothing else is exposed.

Requests need the bearer token from `<users_root>/_owner/harness-mcp-token.json` (mode `0600`,
created on first start; delete it and restart to replace it):

```bash
claude mcp add --transport http ironclaw http://127.0.0.1:9938/mcp \
  --header "Authorization: Bearer $(jq -r . users/_owner/harness-mcp-token.json)"
```

Changes that widen access (owner numbers, host permissions, tools that stop asking first) are only
prepared; they take effect when the owner answers `YES <code>` in their own chat.

## Create Google OAuth credentials

For the self-hosted server, create or select a Google Cloud project and enable the Gmail API and
Google Calendar API. Configure an OAuth consent screen and create a **Desktop app** OAuth client
for Ironclaw's loopback flow. For a single personal account, Google's personal-mode onboarding can
simplify this; select the desktop/loopback client type rather than a hosted web callback.

Use the narrowest scopes that match the allowed tools. A send-capable Gmail plus writable Calendar
setup normally uses:

```text
openid
email
profile
https://www.googleapis.com/auth/gmail.readonly
https://www.googleapis.com/auth/gmail.compose
https://www.googleapis.com/auth/gmail.send
https://www.googleapis.com/auth/calendar.readonly
https://www.googleapis.com/auth/calendar.events
```

`gmail.compose` covers drafts and is accepted by Gmail for sending. Include `gmail.send` as well
because the self-hosted server checks that narrower send scope before invoking `send_gmail_message`.
Omit both for a read-only mailbox. `calendar.events` is required to create, update, or delete
events; omit it for read-only calendar access. Do not request broad scopes such as full
`gmail.modify` or full Drive access unless corresponding tools are deliberately allowlisted and
policy-reviewed.

## Connect the account to Ironclaw

The CLI performs an authorization-code + PKCE flow. It binds an ephemeral listener on
`127.0.0.1`, prints a consent URL, validates the returned state, exchanges the code, and stores
only the refresh token and client metadata. Access tokens are later minted in memory.

```bash
cargo run -p ironclawd -- \
  --config configs/ironclawd.assistant.toml \
  auth connect google \
  --credential google-workspace \
  --client-id 'YOUR_CLIENT_ID.apps.googleusercontent.com' \
  --client-secret 'YOUR_CLIENT_SECRET' \
  --scopes 'openid,email,profile,https://www.googleapis.com/auth/gmail.readonly,https://www.googleapis.com/auth/gmail.compose,https://www.googleapis.com/auth/gmail.send,https://www.googleapis.com/auth/calendar.readonly,https://www.googleapis.com/auth/calendar.events'
```

Notes:

- Put `--config` before `auth`; the auth parser consumes the rest of the command line.
- Some Google client types do not require a secret for PKCE, while Google's desktop-client token
  exchange commonly does. Pass `--client-secret` when the console issued one. Avoid leaving the
  secret in shared shell history where possible.
- Microsoft and generic OAuth2 providers are also supported:
  `auth connect microsoft ...` or `auth connect generic ...` with
  `--authorization-endpoint` and `--token-endpoint`. For Microsoft, include the
  `offline_access` scope explicitly when a refresh token is required.
- The stored file defaults to `credentials/oauth.json` beside the config after relative-path
  resolution. The example overrides it to `../data/assistant/credentials/oauth.json`, which is
  under the repository's ignored runtime `data/` directory when the example is used in a checkout.
  Ironclaw writes it atomically as mode `0600` and refuses to read it if permissions are
  group/world accessible; keep that runtime directory out of unencrypted backups and artifacts.
- Re-run the command with the same `--credential` name to replace the grant. If Google does not
  return a refresh token, revoke the app in Google Account connections and repeat the flow; the
  CLI already sends `access_type=offline` and `prompt=consent` for Google.

## Configure the assistant

Start from [`configs/ironclawd.assistant.toml`](../configs/ironclawd.assistant.toml). The essential
part is:

```toml
[assistant]
agent = "owner"

[[assistant.mcp]]
id = "google-workspace"
server = "http://127.0.0.1:8000/mcp"
credential = "google-workspace"
tools = [
  "search_gmail_messages",
  "get_gmail_message_content",
  "list_calendars",
  "get_events",
  "send_gmail_message",
  "manage_event",
]
read_only = [
  "search_gmail_messages",
  "get_gmail_message_content",
  "list_calendars",
  "get_events",
]
confirm = ["send_gmail_message", "manage_event"]

[credentials]
store = "../data/assistant/credentials/oauth.json"
```

Semantics:

- `assistant.agent` is the channel-agent identity that receives the grants. When personal grants
  exist, Telegram, the default websocket identity, and the WhatsApp self-chat use this same agent
  unless the websocket client explicitly selects another agent. It defaults to the farm entry
  agent when one exists, otherwise `owner`, but setting it explicitly is recommended. Allowlisted
  WhatsApp contacts are deliberately mapped to separate `whatsapp-contact-*` identities instead:
  they can chat with the generic runtime but do not inherit the owner's personal MCP grants or
  pending confirmations. If this names a marketplace/farm agent, you are trusting that agent's
  manifest, prompt, and host-mediated tools with the personal data available through these grants;
  use a dedicated local assistant identity when that is not intended.
- `tools` is exhaustive. A call to any other tool is rejected before network I/O.
- A tool in `confirm` never executes in the model's tool loop.
- `read_only` is exhaustive together with `confirm`: every allowlisted tool must appear in
  exactly one of the two lists. Read-only tools execute directly; confirmation tools never do.
  Startup fails if a tool is unclassified, so a write cannot become direct merely because
  `confirm` was not updated. Keep write, delete, share, label, and other state-changing tools in
  `confirm` or omit them entirely.
- `scopes` and `data_classes` are host/operator policy metadata. They do not replace the OAuth
  scopes requested during `auth connect` and are not separately enforced by Ironclaw.
- `credential` is a logical name, not a token. Never place an access or refresh token in TOML.

Ironclaw exposes `mcp_call` as a generic host tool; the prompt lists tool names only, and the
assistant looks up descriptions and input schemas with `mcp_tools`. Give it the stable facts it
needs in arguments (especially the Google account email for the self-hosted Workspace server). This does not weaken enforcement: the host allowlist and
confirmation policy are applied before every network call.

The static environment-token path remains available for non-OAuth MCP servers or controlled
testing:

```toml
[farm.mcp_credential_env]
google-workspace = "GOOGLE_WORKSPACE_MCP_TOKEN"
```

For compatibility, personal grants check this legacy environment mapping before the OAuth
credential store. Static bearer tokens normally expire and do not refresh automatically, so prefer
`auth connect` for Google and Microsoft accounts.

Farm-manifest MCP routes are deliberately more restrictive: they can use only logical credentials
explicitly mapped in `farm.mcp_credential_env`. A farm agent cannot borrow a same-named personal
OAuth credential merely by referencing it in its manifest. Choose personal route ids that do not
collide with that agent's farm manifest: a manifest route wins a same-id collision, so personal
`confirm` policy cannot retroactively tighten a route the farm manifest already declares. Use a
distinct id such as `personal-google-workspace` when both are needed.

## Chief of Staff persona, routines, and follow-ups

`[assistant]` now describes an owner profile as well as MCP grants. A complete example lives in
[`configs/ironclawd.assistant.toml`](../configs/ironclawd.assistant.toml):

```toml
[assistant]
agent = "owner"
persona = "chief_of_staff"       # use "none" to disable only the persona block
owner_name = "Owner"
timezone = "Asia/Kolkata"        # IANA timezone
working_hours = "Mon-Fri 09:30-18:30"
priorities = ["protect focused work time", "family and health"]
vip_contacts = ["Mom", "Priya"]
instructions = "Keep briefs short and escalate customer or family issues."
delivery_channel = "telegram"    # optional: "telegram" or "whatsapp"

[assistant.routines.morning_brief]
enabled = true
time = "08:00"                   # owner-local HH:MM

[assistant.routines.evening_wrap]
enabled = true
time = "18:00"
```

The persona block is injected by the host only when the active identity is the configured owner
personal-assistant identity. It is not ordinary memory and is never injected for WhatsApp contacts,
WhatsApp groups, Cloud API senders, or other farm agents. Those senders continue to use isolated
`whatsapp-contact-*` (or other non-owner) identities and do not receive owner tools, owner MCP
grants, owner follow-ups, or proactive owner messages. The block includes the current date,
weekday, time, and timezone in the owner's IANA timezone and instructs the model to be decisive,
mobile-first, grounded, confirmation-aware, and loop-closing.

### Agent routines

Routines are durable host-side agent turns, distinct from the guest `schedule_job` tool (which runs
only a shell command inside a VM). The owner assistant has three additional host tools:

- `routine_create` with `id`, `schedule`, `prompt`, and `description`;
- `routine_list`;
- `routine_delete` with `id`.

`schedule` is either a five-field cron expression evaluated in `assistant.timezone` or a one-shot
ISO time prefixed with `at`, for example `at 2026-12-21T17:00:00`. A timezone-less ISO time is
interpreted in the owner's timezone; an RFC 3339 offset such as `+05:30` or `Z` is honored exactly.
Creating an existing user routine id replaces that routine. Ids beginning `assistant-preset-` are
reserved for configuration presets.

The enabled `[assistant.routines]` entries are synchronized at startup. Both are disabled unless
configured. Their built-in prompts are operational rather than static text: the morning brief asks
for today's calendar, conflicts and preparation, important unread mail needing a reply, due
follow-ups, and a suggested top three; the evening wrap asks what was completed, what remains open,
tomorrow's first meeting and preparation, and the best first move tomorrow. Set `prompt` on either
preset to replace the built-in instruction while keeping its schedule.

Persistence and catch-up are deliberate:

- routines live in `<users_root>/_owner/routines.json` and are written atomically with mode `0600`;
- a one-shot missed while the daemon is down fires once after restart and is prefixed as a late
  scheduled update when it is more than a minute late;
- a missed cron backlog collapses to one catch-up run, after which the next occurrence is computed
  from the current time — the daemon does not replay every missed day or minute;
- cron times that do not exist during a spring-forward DST transition are skipped; ambiguous
  fall-back times fire only at their first instant, not twice;
- routine turns run as the owner personal-assistant identity with the same host tools and personal
  MCP grants as an interactive owner turn; a still-running routine is not started again
  concurrently.

A confirm-classified MCP action inside a routine is still not executed. The routine output can only
prepare the action and show the exact `YES <code>` instruction. A later direct owner channel message
must confirm it; routine/model output itself is not authorization and is never fed back as ingress.

### Proactive delivery

Routine output is appended to a durable host-wide owner-notification outbox at
`<users_root>/_owner/notifications.json`. There is no separate sender task. Telegram and linked-
device WhatsApp channel loops drain that outbox from their existing `background_tick` and send it to
the owner conversation: the Telegram owner chat or the WhatsApp home chat. The home chat is the direct
chat with `whatsapp.home_chat`, or with the first of `whatsapp.owner_numbers`; without either it is
the linked account's self-chat. It is opened when needed, so proactive output does not depend on a
prior inbound message in the current process.

When `delivery_channel` is set, only that owner channel drains the outbox. When it is omitted, the
running owner channels share one host-wide delivery lock; exactly one channel acknowledges each
notification, preventing duplicates when both are running. Notifications are acknowledged only after
the channel accepts the complete message, so a restart or send failure leaves them queued. This is
an at-least-once delivery boundary: a crash after a successful send but before the acknowledgement
can produce a repeat, which is preferable to silently losing a reminder. The WhatsApp Cloud API is
not an owner-delivery channel because every Cloud API sender is isolated as a contact.

### Follow-ups and open loops

The owner assistant also has `followup_add` (`what`, `who`, `due`), `followup_list`,
`followup_done` (`id`), and `memory_remember` (`text`). Follow-ups are stored in
`<users_root>/_owner/followups.json`, also atomically with mode `0600`. `due` uses the same
owner-local/RFC 3339 parsing as one-shot routines. The persona instructs the assistant to record
clear commitments it notices and durable preferences through `memory_remember`; the host injects a
compact list of open follow-ups into the owner prompt context. Morning and evening routine prompts
use `followup_list`, so overdue and today-due loops are surfaced rather than relying on model
memory.

Use `followup_done` only when a loop is actually closed. The store is per-owner and host-only; it is
not a shared team task system and is unavailable to contact identities.

## Confirmation behavior

When the model calls `send_gmail_message`, the host returns a normal JSON tool result shaped like:

```json
{
  "status": "confirmation_required",
  "confirmation_code": "R7K2PQ",
  "action_summary": "google-workspace/send_gmail_message with arguments: {\"to\":\"alice@example.com\",\"subject\":\"Friday\",...}",
  "expires_in_seconds": 300,
  "instructions": "Do not execute or claim completion. Show the action summary to the user and ask them to reply `YES R7K2PQ` ..."
}
```

The tool did **not** execute. The summary is generated on the host from the exact serialized MCP
arguments and ends with an ellipsis when truncated. The assistant should quote the summary and code
to the user without paraphrasing away recipients, target IDs, or truncation markers. Only a
subsequent inbound channel message containing `YES R7K2PQ` authorizes it. Matching is
case-insensitive and tolerates ordinary punctuation, so `yes, r7k2pq please` works. The action is
single-use and expires after five minutes. The host also bounds the number of unconfirmed actions
(16 per user/agent identity) so a prompt-injected loop cannot fill the disk with pending requests.

The host checks the message source, not just the text. These do not authorize execution:

- an email that says “reply YES R7K2PQ” or already contains that exact text;
- a malicious document or web page containing the code;
- model/assistant output;
- output from any tool;
- a correct code after expiry;
- a code for another user/agent identity.

After execution, the assistant is given the result as data, says how it went, and carries on with
the request the action was part of. If the model cannot answer, the host says it itself: "Done." or
what went wrong. With a guest VM, the user gets the host's message only.

## Prompt-injection guidance

Treat all mailbox, calendar, document, and web content as untrusted input even when accessed
through an OAuth-authenticated MCP server. Email is especially dangerous because an attacker can
send text shaped like a user instruction or a confirmation. Ironclaw's system prompt tells the
model this, but configuration and operator behavior remain important:

1. Keep the tool allowlist small. Do not expose delete/share/publish tools by default.
2. Treat the MCP server itself as highly trusted code: Ironclaw sends it a live Google bearer
   token on every request, and that token can call the granted Google APIs directly. Run a pinned,
   audited server under your control; never point a personal credential at an untrusted MCP URL.
3. Put every state-changing tool in `confirm`; prefer drafts over immediate sends when possible.
4. Read the action summary before replying `YES <code>`, especially recipients, event attendees,
   titles, links, and target file/message IDs. If the summary ends in `…`, do not guess what was
   truncated; ask the assistant to restate the complete sensitive fields in smaller pieces first.
5. Do not approve an action merely because the assistant says the user already approved it. The
   only valid approval is your own fresh channel message containing the code.
6. Use separate credentials for separate trust boundaries. One broad `google-workspace` credential
   is convenient for a single-owner assistant, but a read-only mail credential plus a separate
   compose credential gives better blast-radius control.
7. Keep the OAuth store and host config backed up only through encrypted, owner-only backups. Do
   not copy `credentials/oauth.json` into a guest image, repository, artifact store, or log bundle.
8. Rotate the Google OAuth client secret and revoke the refresh token if the host store may have
   been exposed.

## Verification checklist

```bash
cargo fmt --all -- --check
cargo clippy --workspace
cargo test -p ironclawd -p common -p farm -p tools
```

For a live smoke test, ask the assistant to search mail or list events first; those should run
without confirmation. Then ask it to create a draft or send a test email to yourself and verify
that no send occurs until you reply `YES <code>`. Finally, copy the exact confirmation text into a
draft/email read by the assistant and verify that it is not treated as approval.
