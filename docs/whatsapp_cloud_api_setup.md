# WhatsApp Business Cloud API setup

Ironclaw can use Meta's official WhatsApp Business Cloud API instead of the
unofficial linked-device protocol. In this mode Meta delivers inbound messages to
`POST /api/channels/whatsapp/webhook`, and Ironclaw sends replies through the
Graph API.

Implemented behavior:

- Meta webhook verification (`GET` with `hub.mode`, `hub.verify_token`, and
  `hub.challenge`).
- `X-Hub-Signature-256` HMAC-SHA256 validation over the exact raw POST body.
- Immediate `200 OK` after validation; message processing continues in a
  background task.
- Deduplication of Meta webhook retries by message ID.
- Filtering to the configured `phone_number_id` when one Meta app webhook carries
  events for multiple business numbers.
- Text, image, audio/voice, document, video, sticker, location, interactive
  button/list replies, and reactions. Status webhooks are accepted and ignored.
- Sender allowlist enforcement, per-sender sessions, rate limiting, and the same
  agent-turn pipeline used by the linked-device WhatsApp channel.
- Inbound media downloads (maximum 8 MiB) into the agent upload flow.
- Outbound text (chunked to Meta's 4096-character limit), mark-as-read, and
  media upload/send.
- Senders hidden behind WhatsApp usernames are addressed with their
  business-scoped user ID (BSUID) when Meta omits the phone number.

Template messages are not implemented yet. Replies are ordinary free-form
service messages and therefore only fit inside Meta's 24-hour customer service
window.

## 1. Create and configure the Meta app

1. Open the [Meta App Dashboard](https://developers.facebook.com/apps/) and
   create or select a business app.
2. Add the **WhatsApp** product.
3. In **WhatsApp > API setup**, select or register the business phone number
   and copy its **Phone number ID**. This is an opaque numeric identifier; it is
   not the access token and is not always the displayed phone number.
4. Create an access token:
   - Meta's temporary test token is enough for initial testing but expires.
   - For production, use a system-user token with the
     `whatsapp_business_messaging` permission. Restrict the system user to the
     app and WhatsApp assets it needs.
5. Copy the app secret from **App settings > Basic**. The app secret is required
   for webhook signature validation and is different from the access token.
6. Generate a random webhook verify token:

   ```bash
   openssl rand -hex 32
   ```

7. Copy the environment template and fill in the secrets. Never commit the
   populated `.env` file. Do not put the access token or app secret in TOML;
   although `whatsapp.verify_token` exists as a fallback, prefer the
   environment variable for it as well:

   ```bash
   cp .env.example .env
   chmod 600 .env
   ```

   Required variables are:

   ```bash
   WHATSAPP_ACCESS_TOKEN=...
   WHATSAPP_APP_SECRET=...
   WHATSAPP_VERIFY_TOKEN=...
   ```

The variable names are configurable in `[whatsapp]` as `access_token_env`,
`app_secret_env`, and `verify_token_env`; the TOML values are names, not the
secrets themselves. If the verify-token variable is absent, Ironclaw falls back
to `whatsapp.verify_token` and then `security.webhook_secret`, but environment
variables are the recommended deployment mechanism.

## 2. Configure Ironclaw

Start from [configs/ironclawd.whatsapp-cloud.toml](../configs/ironclawd.whatsapp-cloud.toml),
then edit:

- `whatsapp.phone_number_id`
- `whatsapp.allowlist`

Use E.164 digits without `+` or punctuation in the allowlist, for example
`15551234567`. An empty allowlist denies every sender. If a WhatsApp username
causes Meta to omit the phone number, use the exact business-scoped user ID
from the webhook (for example `US.13491208655302741918`) in the allowlist.

The example uses Firecracker-backed `guest_tools` execution, which is required
for tool execution and file analysis. Build the guest root filesystem first if
it does not exist:

```bash
./scripts/build-ubuntu-rootfs.sh
test -f kernels/firecracker/vmlinux-6.1.155.bin
test -f rootfs/build/ubuntu-24.04.ext4
```

Start the daemon with the environment loaded:

```bash
set -a
source .env
set +a
cargo run -p ironclawd --features firecracker -- \
  --config configs/ironclawd.whatsapp-cloud.toml
```

If Firecracker needs elevated permissions on the host, use the existing
deployment's sudo/KVM convention and preserve `OPENAI_API_KEY`,
`BRAVE_API_KEY`, `WHATSAPP_ACCESS_TOKEN`, `WHATSAPP_APP_SECRET`, and
`WHATSAPP_VERIFY_TOKEN` in the environment. For a text-only development loop,
`execution_mode = "host_only"` can be used instead, but media/file analysis is
rejected in that mode.

## 3. Expose only the webhook over HTTPS

Meta requires a publicly reachable HTTPS callback URL with a valid certificate;
self-signed certificates are not accepted. Ironclaw's example config binds only
to loopback intentionally. Terminate TLS in a reverse proxy and forward only
the webhook path. Do not expose the admin/control-plane routes publicly.

For example, with Caddy:

```caddy
whatsapp.example.com {
    @whatsapp_webhook path /api/channels/whatsapp/webhook
    handle @whatsapp_webhook {
        reverse_proxy 127.0.0.1:9938
    }
    handle {
        respond 404
    }
}
```

The callback URL is then:

```text
https://whatsapp.example.com/api/channels/whatsapp/webhook
```

The proxy must pass the POST body through byte-for-byte. Signature validation is
performed over the exact raw body, so middleware that rewrites or reformats the
JSON before forwarding will cause Meta requests to be rejected.

## 4. Register the webhook with Meta

1. In the Meta App Dashboard, open **WhatsApp > Configuration** (some app
   layouts show this under **Use cases > Customize > Configuration**).
2. Set **Callback URL** to the HTTPS URL above.
3. Set **Verify token** to the same value as `WHATSAPP_VERIFY_TOKEN`.
4. Choose **Verify and save**. Meta sends a GET request and Ironclaw echoes the
   challenge only when the token matches.
5. Subscribe to the **`messages`** webhook field.

You can test the verification handler locally with:

```bash
curl --fail \
  'http://127.0.0.1:9938/api/channels/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=YOUR_TOKEN&hub.challenge=local-test'
```

Replace `YOUR_TOKEN` with the value from `.env`; a successful response body is
`local-test`.

## 5. End-to-end test

1. Ensure the sender's phone number is in `whatsapp.allowlist`.
2. Send a text message to the business number from that WhatsApp account.
3. Confirm the logs contain `whatsapp cloud webhook messages_count=1` and the
   sender receives the agent response.
4. Send the same message again and then resend/duplicate the webhook if your
   tooling allows it; duplicate message IDs are logged and ignored.
5. Send an image or document with a caption. In Firecracker mode it is
   downloaded, uploaded to the guest workspace, and analyzed according to the
   caption. Files larger than 8 MiB or unsupported/undownloadable media produce
   a clear error response.
6. If the agent creates an artifact, confirm it is delivered as a WhatsApp
   document, image, video, sticker, or audio message according to its MIME type.

## 24-hour customer service window

WhatsApp permits free-form replies only within 24 hours of the customer's last
inbound message. If Meta rejects a send with error `131047`, Ironclaw logs that
the customer service window is closed and returns a descriptive internal error.
Sending an approved template to reopen contact is intentionally left as future
work. Some sends can also be accepted synchronously and fail asynchronously;
those failures arrive in status webhooks, which this implementation accepts but
does not currently turn into user-facing diagnostics.

## Troubleshooting

- **Startup says the access token or app secret is missing**: reload `.env` and
  preserve the variables if starting through sudo or a service manager.
- **Meta verification fails with 403**: the dashboard verify token does not
  match `WHATSAPP_VERIFY_TOKEN` (or the configured fallback).
- **POSTs return 401**: the wrong app secret is configured, the proxy rewrote
  the request body, or the `X-Hub-Signature-256` header is missing.
- **POSTs return 503**: `whatsapp.provider` is not `cloud_api`, WhatsApp is
  disabled, or startup runtime configuration was not created.
- **POSTs return 403**: `security.allowed_channels` does not contain
  `whatsapp`.
- **Webhook is accepted but there is no reply**: check the sender allowlist,
  rate-limit logs, LLM credentials/connectivity, and Graph API errors in the
  daemon logs.
- **Media replies fail**: verify Firecracker execution is enabled and the media
  is no larger than 8 MiB.
- **A username user is ignored**: Meta may have supplied only a BSUID. Allowlist
  that exact `US...`/`CC...`-style identifier; do not convert it to a phone
  number.
- **Outside-window errors**: send a template manually or wait for the user to
  message the business number again; template sending is not implemented yet.
