# Scoped operator access

The private Unix socket carries operator requests. Do not forward it to a VM, a web client or a model. Keep automation off until the previous scheduler has stopped and both maintainers have approved the handover.

## Meeting bridge

Use an isolated browser context. Run `animaworks-v2 client STATE meeting NAME` with a JSON object of string options on stdin. Set up an owner-only `STATE/meeting-NAME.json` containing the numeric loopback port `port` and absolute path `transport`. The trusted transport must be a small owner-only executable script that starts a fresh Chrome instance with its debugging pipe on stdin and stdout. Keep SSH host verification enabled and map the same loopback port at both ends. Only use a dedicated instance because the launcher closes it after verified departure. Supply any control credentials through the input pipe. The browser control and face helpers must use loopback addresses.

The launcher opens `/_meeting` and passes the options directly in memory. The controller requests a 60-second, single-use ticket with POST `/api/meeting/{name}/ticket` on the owner socket. Pass the ticket in memory through the authenticated control connection. The browser makes a same-origin POST to `/_meeting` with `X-AW-Meeting`. Never place tickets in URLs, logs, files or process arguments.

Check the profile with GET `/api/voice/meeting-profile/{name}` in that context before opening `/meeting.html`. A 401 calls for a fresh scoped login. Do not restart the production tunnel or use the operator login to work around it. Only a permitted active profile can receive a ticket. The session lasts at most one hour. The read-only preview rejects voice upgrades. For an active server, connect to `/ws/voice/{name}?mode=meeting`. The meeting model has no agent tools. A second simultaneous bridge for the same profile is refused.

POST JSON with `anima` and `text` on the private socket to `/api/internal/voice/meeting-board` or `/api/internal/voice/meeting-chat`. A leave request takes `anima` at `/api/internal/voice/meeting-leave`. The page must acknowledge the matching operation and ID. A leaving acknowledgement alone does not establish departure. Wait for the page to send `meeting_left`, then check disconnection and loss of profile access. A timeout requires investigation before any repeat.

## GitHub and Chatwork

The operator client reads JSON on stdin with `client STATE external PROFILE SERVICE`. No route ships enabled. An operator-managed private file named `external-PROFILE-SERVICE.json` in STATE binds the provider's numeric actor ID as a string, exact target strings, exact actions and a credential reference. Its fields are `actor`, `targets`, `actions` and `credential` (an array with vault, item and field identifiers for opsa). A profile with multiple provider identities can use a JSON array of these objects. Exactly one object must match both the requested target and action. The operator cannot choose a credential in a request. The file must never contain secret values. A route cannot override a profile denial. No arbitrary HTTP path or shell command is accepted.

The owner socket returns 403 for local denials, 424 for a provider rejection, 429 for throttling, 502 for an invalid provider response, 503 for unavailable credentials and 504 for transport failures. A failed GET may retry once for transport errors or an upstream 502, 503 or 504. A POST is attempted at most once per claim. Treat an uncertain receipt as pending until the provider record has been checked.

GitHub targets use the owner/repository form. Reads support repo, issues, pulls, comments and runs with number or page where applicable. Writes support comment with issue number, create-issue with title and create-pr with title, head and base. A comment requires explicit github_comment permission. Chatwork targets are numeric room IDs. The messages action reads the latest messages. Reply requires a source message ID and derives the reply address from that message. Send and reply require chatwork_send permission. Both reject manually supplied reply tags in the body. Use the reply action with a source message ID so the server can verify the recipient.

Every write needs body and a stable request_id. The server refuses writes during read-only preview or while the legacy server is live. Check both the provider response and the fetched resource before accepting a receipt. SQLite stores the fingerprint and remote ID. A duplicate request returns the verified receipt when available. When the provider returned an ID but the first readback failed, the identical authorized request checks that ID again using GET only, even after a restart. A conflicting request or repeated fingerprint under a different ID is refused. If the ID is missing or the provider record still differs, keep the request pending and reconcile it manually. Never retry by changing the request ID or deleting the claim.

### Local speech

Set AW_V2_WHISPER_BIN and AW_V2_WHISPER_MODEL to absolute paths for whisper-cli and a multilingual GGML model. AW_V2_WHISPER_SHORT=1 uses 500 encoder frames on inputs up to seven seconds. Compare wake words against the normal context before enabling this option. The meeting page uses a local PCM energy gate and the server checks recognized text against the profile's wake words and exclusions before any model request. The gate also picks up some background noise.

AW_V2_IRODORI_PORT explicitly selects a local speech service on IPv4 loopback. It must accept POST /voice and return WAV. A profile selecting Irodori supplies the voice ID and speed. Other profiles use service defaults in this mode. Redirects and environment proxies are disabled. Leave this setting unset to keep the macOS synthesizer. No voice service or scheduled job is installed by these settings.

For Japanese meeting names that Whisper mishears, the optional phonetic_hint field in meeting.json accepts 2 to 16 Katakana characters matching a configured wake word. Only use a public alias because whisper-cli receives the hint in process arguments. This does not add a wake word. Test unrelated speech and silence as well as the intended call before deployment.

### Meeting model and speech overrides

A private file `voice-route-PROFILE.json` in STATE selects meeting-only providers. The optional `front` object contains an Azure OpenAI HTTPS origin in `endpoint`, a `deployment`, the API `version` and a three-part opsa `credential` reference. The deployment must match the profile's `voice.front_model` with the azure/ prefix. The optional `speech` object contains a Gemini `model`, `voice_id` and its own `credential` reference. Both the provider and voice ID must match the profile. Use mode 0600.

Enabling these routes sends addressed transcripts to the selected model and response text to the selected speech service. The model has no tools. Provider errors stop the operation. Validate the provider permissions and the permitted data destination before enabling a route.
