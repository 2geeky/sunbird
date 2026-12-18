# Desktop plugin sessions, sound, and source links

These additions let desktop plugins hold local Discord RPC presence, suppress game activity for a resource's lifetime, request short sound cues, and expose their source URL. The host owns the native operations. Plugins choose when to acquire and release them.

Quest enrollment, progress reporting, and reward claims remain plugin responsibilities. A local RPC session does not send quest requests or inject native detected-game records.

## Interfaces and grants

| Interface | Addition | Grant | Platforms |
| --- | --- | --- | --- |
| `sunbird:plugin/discord-write` | `start-game-session(application: snowflake)` | `discord_write` | Desktop. |
| `sunbird:plugin/discord-write` | `suppress-game-activity-for(expected-account)` | `discord_write` | Calibrated arm64 desktop builds. |
| `sunbird:plugin/discord-write` | `suppress-game-activity(restore-shown: bool)` | `discord_write` | Legacy ABI, returns an error. |
| `sunbird:plugin/discord-write` | `start-game-session-protected(application, protection)` | `discord_write` | Desktop, requires a valid suppression resource. |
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
suppress-game-activity-for: async func(expected-account: snowflake) -> result<activity-suppression, string>;
```

The legacy import keeps its original synchronous ABI and resource type. It now returns a descriptive error before any platform access or setting write, for both Boolean values. A Boolean cannot identify its source account. Even an account-owned cached value does not prove the current native setting.

Existing components can still link. Their hidden mode is unavailable through this import. A plugin that requires hiding must stop presence creation when acquisition fails. This is degraded compatibility.

The additive asynchronous operation checks the expected account against the confirmed front account. It pins a retained native client. It reads the current native visibility and hides it in the same native store update callback. It uses no SQLite snapshot or guest-provided value. Account, client and plugin instance are checked before the callback and before resource insertion. Cancellation or a stale result releases the resource through normal cleanup.

The native bridge reuses the setter's snapshot adapter and mutation callback. The locator derives their addresses and field offsets from the running build. It validates the callback ABI and refuses unknown layouts. The current calibration supports arm64. Other architectures and unrecognized builds return a recoverable error before setting mutation. A missing status or unset visibility uses the native default, shown. Invalid tags return an error.

Host setting writes and suppression cycles use the existing activity mutex. Fresh reads and hiding use the same native store guard, so no snapshot crosses an unlocked interval. Shared holders keep the first value. No lifecycle lock is held while waiting for the native store guard or an asynchronous result.

The native holder implementation keeps its existing client-scoped sharing, successful host disable protection, expired Weak transfer and stale destructor checks. Successful explicit enables clear idle disable protection. Failed writes preserve it. Native restoration remains pinned to the original retained client.

### Protected session ownership

```wit
start-game-session-protected: async func(application: snowflake, protection: borrow<activity-suppression>) -> result<game-session, string>;
```

This additive operation binds publication to the suppression's account and retained client. It also checks the requesting plugin instance. It retains its own suppression reference before native work starts. Pending work and live sessions keep that reference until clear has been attempted and the connection has closed. Wasm resource destruction order cannot release the associated protection early.

Cancellation, a trap, unload, rejected publication, timeout and failed resource insertion follow the same ownership rule. The lifecycle lock covers only the synchronous native mutation or IPC publication authorization and its nonblocking write. It never covers an acknowledgement wait.

To stop hiding, close the protected session first. Then release the suppression resource. Start an ordinary session if presence should continue without hiding. Dropping only the suppression handle keeps protection while associated sessions or pending operations still exist.

Use `suppress_game_activity_for(expected_account).await?`, then `start_game_session_protected(application, &protection).await?`. If hiding is required, an acquisition error must stop presence creation. Ordinary unprotected session creation remains available for an explicit hide-off choice.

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

## Security boundary and failure handling

Activity suppression protects the privacy and lifetime of local presence. The existing `discord_write` grant remains required. An expected account is an assertion about the confirmed front account, not permission to select another account.

Acquisition pins the original retained client. It checks account, client and plugin lifetime in the native update callback and again before resource insertion. Current visibility is read and hidden under one native store guard. Guest restore values and SQLite snapshots do not participate. Native layout validation includes the callback ABI, visibility fields and zero settings index. Unknown layouts, invalid state and unsupported architectures refuse acquisition. The restore setter must be installed first.

Protected creation derives ownership from the host-issued suppression resource. Pending and live operations retain it through clear and connection close. Cancellation, unload, same-name replacement, failed insertion and traps use this ownership rule. ResourceTable ordering cannot release protection before associated cleanup. Restoration targets the original client. Successful explicit disables prevent stale restoration. Clear remains best effort, and restoration can fail. No crash-safe cleanup is guaranteed.

This boundary covers the protected presence APIs. It does not make every consumer REST request an account-bound transaction or recall requests already in flight. Consumers must recheck their run context after asynchronous work and discard stale results. Required hiding must fail closed instead of falling back to ordinary visible presence.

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
- Retaining protected pending publication through acknowledgement, timeout, rejection and revocation, with clear and connection close before restoration.
- Wasm resource-table destruction in both insertion orders and with reused slots, plus failed table insertion.
- WAV structure, lengths, amplitude bounds, native macOS sound-data initialization and process recovery after pipe backpressure or a hung player.
- Optional source metadata in Wasm components and JavaScript headers.

These tests use local fixtures. They do not establish live compatibility with every Discord build or operating system. Report the client, OS, build and missing evidence separately from fixture results.

### Account isolation coverage

Controlled fixtures use synthetic identities. They cover both account directions, delayed A-B-A transitions, absent identity, retained-client replacement, unload, same-name plugin replacement, cancellation, stale successful results and failed resource insertion. Rejected protected operations must produce no writes or publication on the replacement account. Restoration must target the original retained client.

The teardown fixtures cover pending publication through acknowledgement, timeout, rejection and revocation. They also cover both ResourceTable insertion orders, reused slots, multiple protected sessions and actual Wasm trap teardown. Host cleanup does not assume guest destructors execute after a trap.

### Recorded validation, 2026-12-18

Reviewed upstream revision: `35ee28abfe9cbb7399bf32eb6f5f6635e234a05b`. Matching fork revision: `1075d629e7407683896007310f3c3ac5d99f04fd`.

| Layer | Result and scope |
| --- | --- |
| Host library tests | 308 upstream and 309 fork tests pass. Nine isolated runtime tests were also executed separately. |
| API and native fixtures | SDK-built Wasm probes, WIT compatibility, strict host Clippy and 18 original-native-leaf replay cases pass. |
| Mutation checks | Six privacy and six earlier lifecycle/audio mutations fail focused regressions. Original bytes were restored before clean validation. |
| Migrated components | Full components link and instantiate on the upstream head. Matching-fork component trap teardown checks pass. |
| Account switching | Controlled fixtures only. No live logout/login or account-switch test was performed. |
| Native privacy release | Both real-client release outcomes pass on the matching fork, as described below. |

The real-client test used Sunbird desktop on macOS 27.2.1 (26B131), arm64. Client Settings reported stable 687742 (`66c2368`), desktop `0.0.421 arm64`. Native bundle metadata separately reported `2.0.100825`. The relevant native settings, desktop platform and host import files were checked byte-identical between the two reviewed revisions.

With no holder, explicit host disable succeeded. Acquisition and release left activity sharing off. After a successful explicit host enable, acquisition hid activity and release restored it to on. Each phase was observed through the client's persisted settings protobuf after six seconds. Both legacy Boolean values were refused without changing visibility. The final setting was off and the diagnostic component was removed. See the [detailed evidence](https://github.com/sunbird-tools/sunbird/pull/787#discussion_r4972927549) and [accepted review finding](https://github.com/sunbird-tools/sunbird/pull/787#discussion_r4972933787).

Live local RPC publication, an acknowledged RPC clear, visible source actions and audible playback remain unverified. Windows, Linux, Intel macOS, other builds and other native layouts were not tested live. Audio subprocess fixtures ran on macOS and do not establish Linux runtime behavior. Full platform checks have toolchain and dependency limits. Root SDK tests required uncached locked talc 5.2.0; the isolated probe used cached talc 5.1.1. Missing checks are not passes.

## External references

- [Discord RPC over IPC](https://docs.discord.com/developers/topics/rpc#rpc-over-ipc).
- [NSSound data initialization](https://developer.apple.com/documentation/appkit/nssound/init(data:)).
- [PlaySound](https://learn.microsoft.com/en-us/previous-versions/dd743680(v=vs.85)).
- [aplay](https://manpages.debian.org/bookworm/alsa-utils/aplay.1.en.html).
- [Child process lifetime and reaping](https://doc.rust-lang.org/std/process/struct.Child.html).
- [Nonblocking descriptor configuration](https://docs.rs/libc/latest/libc/fn.fcntl.html).
