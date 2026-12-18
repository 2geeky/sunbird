# Desktop plugin sessions, sound, and source links

These additions let desktop plugins hold local Discord RPC presence, suppress game activity for a resource's lifetime, request short sound cues, and expose their source URL. The host owns the native operations. Plugins choose when to acquire and release them.

Quest enrollment, progress reporting, and reward claims remain plugin responsibilities. A local RPC session does not send quest requests or inject native detected-game records.

## Interfaces and grants

| Interface | Addition | Grant | Platforms |
| --- | --- | --- | --- |
| `sunbird:plugin/discord-write` | `start-game-session(application: snowflake)` | `discord_write` | Desktop. |
| `sunbird:plugin/discord-write` | `suppress-game-activity(restore-shown: bool)` | `discord_write` | Desktop. |
| `sunbird:plugin/ui` | `play-sound(cue: sound)` | Base UI interface. | Desktop. |
| Plugin manifest | Optional `source` URL. | No additional grant. | Source action appears on the desktop plugin page. |

The WIT definitions live in [discord.wit](../wit/discord.wit) and [ui.wit](../wit/ui.wit). The SDK generates Rust bindings from them. Other platforms keep the platform trait's refusal behavior. They do not gain desktop IPC or sound backends from these additions.

## Local game sessions

The WIT contract is:

```wit
resource game-session;
start-game-session: async func(application: snowflake) -> result<game-session, string>;
```

The runtime captures the confirmed account before starting native work. It checks the account again before each connection attempt, before the activity write and before returning the resource to the plugin.

The desktop backend checks candidate IPC sockets or named pipes. It requires the server process ID to match the process running the host. It then requires the account ID in Discord's `READY` response to match the captured account. A positive application ID is required.

On Linux, a full accept queue makes the host skip that socket immediately.

The activity write and plugin unload use the same lifecycle lock. An attempt from an unloaded or replaced instance cannot start a new write. The lock is released before waiting for a reply.

On success, the host sends `SET_ACTIVITY` with a start timestamp. It waits for the matching command acknowledgement. Only then does it return a session resource. The session worker services IPC pings while the resource is held.

Dropping the resource attempts to clear activity on that connection and closes it. Plugin unload or a Wasm trap releases resources through the host's resource table. Clearing is best effort if Discord has already closed the connection.

Missing sockets, a foreign server process, an account mismatch, a protocol error, or a rejected activity returns an error string. The backend does not switch accounts or attach to another Discord process as a fallback.

The backend bounds IPC frames to 64 KiB. Reads use bounded waits. Oversized frames and malformed responses fail instead of being accepted as an activity acknowledgement. Ping payloads are echoed as bytes, so they need not be JSON.

The host permits up to 16 simultaneous IPC sessions across all plugins, including pending connections. It rejects excess requests before opening a socket. Failed attempts, disconnects and resource release free capacity. Held sessions share one host worker. It services each connection in bounded read steps and expires an incomplete frame after two seconds. Releasing a resource does not wait for missing frame bytes. Cleanup stays best effort after connection loss.

This API manages Rich Presence over local IPC. It does not create an entry in Discord's native detected-game store. A plugin that reports quest progress must treat REST results separately from presence state.

## Temporary activity suppression

The WIT contract is:

```wit
resource activity-suppression;
suppress-game-activity: func(restore-shown: bool) -> result<activity-suppression, string>;
```

Acquire this resource before creating presence that should stay hidden through host-mediated setting changes. The caller supplies the game-visibility value read before the first acquisition. The host does not read that cached value for the caller. A plugin that reads `UserSettings` through the gateway store also needs the `gateway` grant.

The host resolves the confirmed account to its retained native client. It changes `status.show_current_game` through Discord's own settings setter. It does not construct a raw settings-proto PATCH.

Suppression ownership is shared per native client:

1. The first holder hides activity and records the supplied restoration value, unless a successful host disable for that client requires `false`.
2. Later holders share the suppression. Their values do not replace the first value.
3. Host calls to `set-game-activity(true)` or `set-account-switch("status.show_current_game", true)` are refused while suppression is held for that client. Other settings and clients are unaffected.
4. Releasing an intermediate holder keeps suppression active.
5. A successful host call to disable game activity for that client, before or during suppression, keeps the restoration value at `false` across later cycles. Only a successful explicit host enable clears this protection when no holder remains.
6. Releasing the last holder restores the saved value, including `false`, in the original client. Restoring `false` retains disable protection for later cycles, even if no explicit host disable preceded acquisition.

Restoration targets that same client after an account switch. A manual setting change made directly in Discord can make activity visible while suppression is held. The host cannot detect or prevent those changes. They do not replace the saved restoration value. A whole-process crash can interrupt cleanup. A missing or rejected settings setter returns an error on acquisition. A failed restoration is logged and conservatively retains disable protection. No retry enables activity.

Callers must supply the actual previous value. A successful host disable overrides a stale `true`, but the host never promotes the first holder's supplied `false` to `true`. Protection lasts for the same retained native client in this process, with at most one entry per protected client. A direct Discord UI enable after a host disable is invisible to this mechanism. Later suppression can therefore leave sharing off until an explicit host enable succeeds. The host cannot certify arbitrary plugin input, external edits or state from a new process. Do not promise crash-safe restoration or treat resource release as an undo of every manual change made while it was held.

## Completion sounds

The WIT contract is:

```wit
enum sound { complete, queue-complete }
play-sound: func(cue: sound) -> result<_, ui-error>;
```

`complete` requests one short tone. `queue-complete` requests three ascending tones. Both use a generated 24 kHz mono PCM WAV with short amplitude ramps and pauses. The host does not download audio or change system volume or mute state.

Desktop JavaScript exposes the same cues through `phoenix.ui.playSound("complete")` and `phoenix.ui.playSound("queue-complete")`. An unknown JavaScript cue throws. Requests share one playback worker with at most four pending cues and one active cue. A full queue or a worker-start failure returns an error through the relevant UI or JavaScript error path. Backend initialization and playback failures occur after acceptance and are logged. A later request can retry worker creation if it failed.

| System | Backend | Failure boundary |
| --- | --- | --- |
| macOS | `NSSound` plays copied WAV data on the main thread. | The worker checks the delegate result. It logs failed playback or a missing callback after three seconds. |
| Windows | Synchronous `PlaySoundW` on the playback worker with the generated in-memory WAV. | Backend failures are logged. |
| Linux | `aplay --quiet -` fed through stdin by the playback worker. | Backend failures are logged. Input writing and process completion share a three-second deadline. On failure the worker closes input, terminates the child and reaps it before the next cue. `aplay` must be installed. |

Playback is asynchronous. A successful call means the host queued the request. It does not prove that the user heard it. Plugins should provide a setting for optional cues and retain a useful visual completion state.

## Plugin source URL

Rust plugins can set the optional `source` field in `sunbird_sdk::plugin`. JavaScript plugins can use a `// @source` header. The value survives component metadata loading into the runtime header.

The desktop plugin page shows the GitHub logo and label for URLs that start with `https://github.com/`. Other HTTPS links use the Source label and an external link icon. It opens the URL through the existing desktop URL handler. Other schemes produce no source action. Plugins without the field keep their existing controls.

The action is separate from the page footer's lifecycle controls. The URL is publisher metadata. It is not a signature, a provenance check, or a promise that the linked site is trusted.

## Verification

Focused tests cover:

- Rejecting a different account before setting activity.
- Requiring the matching activity acknowledgement and clearing a rejected attempt.
- Clearing a confirmed session on resource release.
- Rejecting oversized frames before reading their body.
- Echoing binary ping payloads before reading the next response.
- Keeping suppression active until the last holder releases it, with restoration in the original client.
- Preserving successful host disables before and during suppression across repeated cycles, concurrent holders and both release orders.
- Keeping clients isolated, handling failed setting writes without losing protection, and clearing protection only after a successful explicit enable.
- Inheriting an expired holder's restoration value and ignoring its stale destructor.
- WAV structure, lengths, amplitude bounds, and native macOS sound-data initialization.
- Optional source metadata in Wasm components and JavaScript headers.

These tests use local fixtures. They do not establish live compatibility with every Discord build or operating system. Live IPC ownership checks, native settings calls, visible source actions, and audible playback need client-level evidence. Report the client, OS, build, and any missing evidence in the contribution.

## External references

- [Discord RPC over IPC](https://docs.discord.com/developers/topics/rpc#rpc-over-ipc).
- [NSSound data initialization](https://developer.apple.com/documentation/appkit/nssound/init(data:)).
- [PlaySound](https://learn.microsoft.com/en-us/previous-versions/dd743680(v=vs.85)).
- [aplay](https://manpages.debian.org/bookworm/alsa-utils/aplay.1.en.html).
