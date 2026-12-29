# macOS display profiles for iOS controllers

This branch extends the macOS host in RustDesk 1.5.5. The standard iPad app and the network protocol stay unchanged.

## Enable

Create `display-profiles/ios.json` in the **host user's RustDesk preferences directory** (normally `~/Library/Preferences/com.carriez.RustDesk/`). The host reads it on the next remote-control login. An example for all authorized iOS controllers follows.

```json
{
  "default_size": [1280, 960],
  "restore_seconds": 30,
  "peer_ids": []
}
```

To limit the profile to specific tablets, list their RustDesk IDs as strings without grouping spaces in `peer_ids`. iPhones also report iOS. These self-reported IDs only select preferences. Normal RustDesk authentication and control permissions still apply. A missing or invalid settings file disables automatic changes. Set the delay to zero for immediate restoration. The maximum is 300 seconds.

## Behavior

- An eligible controller connecting to an idle desktop gets a logical size on each online display before receiving the monitor list. The Mac selects a supported mode via the existing CoreGraphics implementation. An unsupported size leaves that screen alone.
- A successful resolution command updates the preference for that controller and monitor. Capture pixels and the Retina scale are independent of the stored size. Switching monitors ignores cached client dimensions in the switch message. A separate resolution command still takes precedence, including one sent automatically by the client at login.
- Settings are saved as `ios-<SHA-256 of peer ID>.json` beside the settings file. Monitor keys use vendor, model and serial number, falling back to the display unit when the serial is zero. Displays with missing or duplicate serial numbers may not have stable unique keys. To reset a client's preferences, remove its file while disconnected.
- After the last remote-control connection closes, the host waits before restoring the original logical sizes. The same peer can reconnect without reverting the desktop. Another controller connecting during the wait gets the original desktop first. An additional simultaneous controller does not automatically apply another layout.
- The timer and the original sizes live in the running host process. Keep the host running until the timer completes. Force-quitting or restarting the host during the grace period can leave the remote sizes in place. Restoration uses the existing macOS mode selection and does not guarantee a particular refresh rate or pixel density.

## Verification

Build with the upstream macOS toolchain and the matching Flutter bridge. Run the focused suite with the macOS arm64 features.

```sh
cargo test --locked --lib --features flutter,hwcodec,unix-file-copy-paste,screencapturekit -- server::connection:: server::display_service:: server::video_service::
```

For a live acceptance test, record the local sizes, connect from the iPad, change one monitor, switch monitors, disconnect and reconnect within the grace period. Confirm the per-monitor sizes persist. Disconnect again and check that each local size returns once the timer expires. Verify that a view-only login and a file transfer do not apply a profile. Use a locally accessible Mac when changing the app's signing identity, since macOS may request new permissions.
