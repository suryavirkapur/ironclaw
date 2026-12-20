# Personal-assistant MCP access (Gmail and Google Calendar)

Ironclaw can give the owner-facing assistant access to mail, calendar, and documents through
streamable-HTTP MCP servers without putting OAuth tokens in the guest or in the model context.
The host enforces three separate controls:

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
access tokens ─────── broker memory only, cached until 60 seconds before expiry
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

Ironclaw currently exposes `mcp_call` as a generic host tool rather than importing each MCP
server's `tools/list` schemas into the planner. Use conservative tool names, test them yourself,
and give the assistant stable facts it needs in arguments (especially the Google account email for
the self-hosted Workspace server). This does not weaken enforcement: the host allowlist and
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

After execution, the channel receives a direct host message saying the action succeeded or failed.
The original model turn does not resume automatically; the user can ask a follow-up question.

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
