# Desktop plugin sessions and sound

Desktop Wasm plugins can use these host APIs:

- `discord-write.start-game-session(application)` starts a local Rich Presence session over Discord RPC IPC. The host checks the IPC server process and the account in its `READY` response. Releasing the handle clears the activity. The session does not send quest requests.
- `discord-write.suppress-game-activity(restore-shown)` hides game activity until the last handle is released. The plugin supplies the previous value from `UserSettings`. The host restores it in the original client, including after an account switch. Plugin shutdown or failure releases the handles. A whole-process crash can interrupt restoration.
- `ui.play-sound(complete | queue-complete)` plays a quiet tone or three ascending tones without changing system volume. macOS uses `NSSound`, Windows uses `PlaySoundW`, and Linux requires `aplay`. Desktop JavaScript exposes the same operation as `phoenix.ui.playSound`.

The IPC server must belong to the process running the host. Missing sockets and rejected connections return errors. The host does not switch accounts or select an IPC socket without checking identity.

The IPC contract follows [Discord RPC over IPC](https://docs.discord.com/developers/topics/rpc#rpc-over-ipc). The native sound backends use [NSSound](https://developer.apple.com/documentation/appkit/nssound/init(data:)), [PlaySound](https://learn.microsoft.com/en-us/previous-versions/dd743680(v=vs.85)), and [aplay](https://manpages.debian.org/bookworm/alsa-utils/aplay.1.en.html).

Tests cover account rejection, session acknowledgement and closure, visibility restoration after the last handle, and WAV structure and amplitude. These tests do not establish compatibility with every operating system or Discord version.
