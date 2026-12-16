# uunet

[简体中文](README.zh-CN.md)

A terminal UI (TUI) tool for the UU Remote protocol: sign in with your own
UU account, see your devices, and set up bidirectional TCP port mapping
between the machines you own — without the desktop client.

> ⚠️ **Disclaimer** — uunet is an unofficial third-party client built on
> reverse-engineered protocol knowledge. It is not affiliated with, endorsed
> by, or certified by NetEase. You must use your own accounts and only
> connect to devices you are authorized to control. The official service
> terms apply to the use of NetEase services:
> https://adl.netease.com/d/g/uuremote/c/licenseandservice?type=pc&direct=1
>
> 📮 **Takedown / infringement contact** — if any content in this
> repository infringes your rights, open an issue at
> https://github.com/L-jasmine/uunet/issues (or contact the repo owner)
> and the offending content will be removed promptly upon verification.
>
> 📢 **Requests to the official product** — we strongly hope NetEase will
> bring **port-mapping support to the Android client** and ship an
> **official Linux client**.

## Features

- **Login** — scan a QR code with the UU Remote mobile app, or restore a
  saved session from the token file (no re-scan until it expires)
- **Device list** — the machines under your account, online state included
- **Controller** — map TCP ports on *other* nodes to your local machine:
  uunet joins the target's room, negotiates WebRTC, and forwards local
  connections over the authenticated data channel
- **Controlled** — expose this machine's ports to *other* nodes: register
  online, accept port-mapping sessions, and dial out per-connection through
  a dial whitelist you control
- ** resilient in restricted environments** — when netlink/getifaddrs is
  denied by a sandbox or security policy, ICE falls back to a
  default-route interface so sessions can still use STUN/relay paths

## Build

Linux x86_64 (Arch-based distros are the primary target):

```bash
git clone https://github.com/L-jasmine/uunet.git
cd uunet
cargo build --release
```

No extra system packages are needed beyond a working Rust toolchain;
WebRTC/KCP stack and codecs are vendored under `vendor/` with
`[patch.crates-io]` overrides.

## Usage

```bash
./target/release/uunet          # start the TUI
./target/release/uunet --host   # + enable the controlled (mapping) service after login
```

Keys inside the TUI are shown at the bottom of each page:

- **Login** — scan the QR code with the mobile app
- **Devices** — `Enter` opens the selected device's mapping page, `h` the
  controlled whitelist page
- **Mapping page** — `a` add rule, `Space` enable/disable, `c` connect or
  disconnect the mapping session, `r` network controls, `d` delete
- **Host page** — manage the dial whitelist (targets this machine may be
  asked to connect to)

### Default 20-second warmup on peers with a screen

Use `./target/release/uunet --no-screen-warmup` for data-only forwarding. Warmup uses extra bandwidth and does not guarantee a speedup. Headless peers skip it immediately; missing, conflicting or timed-out screen information also skips warmup.

Use only with permission. By default, a manual connection requests **real screen capture** only when the remote peer reports a usable live screen and supports capture, and discards media without decoding, displaying or saving it. Automatic retries do not repeat warmup. The 20-second timer starts at track registration because media can arrive during setup. The controller requests video stop at expiry and closes the session if it cannot send stop or video continues after a short grace period. **Audio may continue until disconnect.** Press `r` then `Tab` to inspect media rates. If no compatible screen is available, mapping proceeds without warmup.

### Routes and diagnostics

For compatible peers (platform 1 ≥ 4.47.0, macOS ≥ 4.46.0), the controller sends verified account rights over TEXT after the PB handshake. Press `r` to check peer acknowledgement. Forwarding waits at most two seconds for this step; retries continue in the background. Active sessions poll for fresh verified snapshots at intervals of up to five minutes, sooner near expiry. This is not a push subscription. An acknowledgement does not imply a faster route.

`c` uses the last successful per-device choice. New devices use smart selection: connect with the server defaults first, then try one TLS restart only on an actual cross-border relay when both rights are verified, automatic switching is not disabled and TURNS is available. Domestic and direct routes are left alone. If account rights cannot be verified, automatic mode can still connect without an entitlement snapshot. Press `r`, choose with ↑/↓ and press Enter to connect or restart ICE on the current session. Esc returns to the rules. All modes honor forced relay. Official default follows signaling policy without uunet’s proactive TLS upgrade. Manual relay requires verified access. Ordinary relay allows TURN and TURNS. UDP relay only uses provided `turn:` UDP URLs (UDP is the default when transport is omitted); it fails rather than silently switching protocols. TLS relay only uses server-provided `turns:` URLs. TLS does not guarantee a faster or different server.

Press `Tab` in network controls for the receive pipeline. TLS supports live renegotiation. For ordinary relay, UDP-only or restoring defaults in forced relay rooms, press `c` to disconnect, wait for the session to close and press Enter to reconnect. This ends active TCP transfers. Upstream answerers interpret ICE restart type 1 as TLS, not UDP-only.

Allow at least five seconds between requests. The panel shows the actual local relay protocol, ICE generation and local SCTP sender counters, not the remote download retransmission rate. Switching can interrupt TCP streams. If unconfirmed after 15 seconds, check the selected route or disconnect with `c` and reconnect via the panel. Reconnects use the last confirmed manual choice. If TLS startup fails or a connection drops during the upgrade, the next retry uses server defaults. Automatic upgrades and temporary fallback never overwrite the preference.

The mapping header shows the room's cross-border flag, ICE candidate types (`relay` on either side indicates a relay), ICE RTT, and aggregate TCP payload rates in B/s, KiB/s or MiB/s from the controller's perspective. Compare the same file, direction and target. Filter logs for `mapping selected transport`, `mapping sample`, `mapping SCTP` and `mapping handshake timeout`; do not share raw logs or session files.

#### Advanced diagnostics

Default logs in `~/.uunet/logs/` omit periodic samples. Add `--log-level warn,uunet=debug` to collect the detailed diagnostics described here. The `r` → `Tab` page shows both relay protocols when known. Fingerprints identify relay candidate IPs within this process only, not physical servers. The idle baseline uses the minimum of the last 30 idle RTT samples after two quiet intervals, reset on route changes. Jitter smooths absolute successive RTT differences. Session averages include idle time; peaks use roughly one-second samples. Local write times include scheduling delays. SCTP receive credit is the last advertised window; chunks received above a TSN gap are not a packet loss rate.

**Experimental SCTP ACK comparison:** after connecting, press `r` → `Tab` → `a` to cycle normal (up to 50 ms), fast (up to 10 ms), immediate and back to normal. This only changes local receive acknowledgements for the current association. It does not restart ICE or persist across connections. Immediate ACK may increase upstream traffic. Compare roughly 60 seconds per mode during the same continuous download. Filter logs for `mapping ACK policy applied` and `mapping layers`. Outside network controls `a` still adds a rule.

SCTP diagnostics show local SRTT, estimated RTO, the armed T3 interval including backoff (not a countdown), unacknowledged and queued payload bytes. DATA gaps include all channels and idle time and are not a loss measurement. The panel updates approximately every second; `mapping SCTP` logs summarize maximum completed gaps and sampled queue peaks over roughly ten seconds. Check both endpoints: UDP-only applies locally, not necessarily to the remote peer.

During transfers `mapping layers` compares ICE, decrypted DTLS, SCTP DATA, FILE messages and TCP mapping payloads about once per second. These stages include different channels and overhead; byte differences are not packet loss. Size buckets in bytes: ≤4096, 4097–65535, 65536, 65537–65664, larger. `mapping mux` counts unmatched packets and buffer drops before and after decryption. Pipeline counters do not record HTTP content.

### Configuration files

| Path | Purpose |
|---|---|
| `~/.config/uunet/identity.json` | local device identity (`client_id`, server-issued `device_id`) |
| `~/.config/uunet/session.json` | login token (chmod 600, written after QR login) |
| `~/.config/uunet/host.json` | dial whitelist for the controlled side |
| `~/.config/uunet/routes/<device>.json` | per-device network preference (auto / official / relay / udp / tls) |
| `~/.config/uunet/rules/<device>.json` | per-device port-mapping rules |
| `~/.uunet/logs/` | rolling log files |

## License

uunet is a port and adaptation of the
[OpenUUYC](https://github.com/djkcyl/openuuyc) /
[omarchyuu](https://github.com/keatsyh/omarchyuu) implementation, and a
substantial portion of the signaling, WebRTC, and forwarding code in this
repository is derived from those projects.

- **Ported portions** (signaling, RTC negotiation, PB control frames,
  forwarding protocol and transport, presence flow) remain subject to the
  [OpenUUYC Copyright, Provenance and License Notice](NOTICE-OpenUUYC),
  reproduced verbatim in `NOTICE-OpenUUYC`. That notice is **not** an
  open-source license: rights beyond what it and applicable law grant are
  reserved by their authors, and interoperability-related use is subject to
  the boundaries described there.
- **uunet's own original code** (the ratatui UI layer, the NRD client
  glue, configuration/session persistence, and packaging scripts) is
  released under the [MIT License](LICENSE).

See also [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) for vendored
dependencies and provenance details.

## Acknowledgements

- **[OpenUUYC](https://github.com/djkcyl/openuuyc)** by **djkcyl** and
  contributors — the original Rust UU Remote client. The protocol
  implementation, contracts, and code that uunet ports come from this
  project.
- **[omarchyuu](https://github.com/keatsyh/omarchyuu)** — the Linux
  adaptation of OpenUUYC. The ICE/SDP/vendor wiring, forwarding protocol
  extensions, and many of the ported modules in uunet are based on it.
- **[webrtc-rs](https://github.com/webrtc-rs/webrtc)** and the patched
  fork shipped under `vendor/` — the WebRTC/SCTP/ICE foundation.
- **[ratatui](https://github.com/ratatui/ratatui)** and
  **[ratatui-kit](https://github.com/yexiyue/ratatui-kit)** — the terminal
  UI framework.
- **NetEase UU Remote** is a product of NetEase; the names are referenced
  only to identify the interoperability target. uunet is not affiliated
  with, endorsed by, or certified by NetEase, and does not grant any right
  to use NetEase services.
