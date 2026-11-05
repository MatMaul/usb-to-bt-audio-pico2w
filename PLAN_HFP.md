# Plan: handset mode (HFP with HSP fallback)

This is the working plan for adding call audio to `usb-to-bt-audio-pico2w`.
It assumes the reader has read [`README.md`](README.md) and [`PLAN.md`](PLAN.md).

The goal is that the PC sees one USB **headset** instead of a USB speaker: the
board keeps forwarding music to a Bluetooth speaker or headset over A2DP, and
when the PC opens the microphone it routes the same link's audio over HFP
(or HSP for a headset that has no HFP) so a softphone call works in both
directions.

## Where we are

- The board enumerates as a UAC1 **speaker only** (`src/usb_audio.rs`) and
  forwards the host PCM to an A2DP source (`src/pipeline.rs`).
- The link bonds with one peer, discovers it by class of device, and accepts
  inbound links only from that peer (`src/link.rs`, `src/target_policy.rs`).
- `bt-classic-rs` already implements everything needed on the Bluetooth side:
  - `bt-classic-hfp::hfp` — HFP Hands-Free and Audio Gateway facades, the
    Service Level Connection, indicators and call control, CVSD and mSBC.
  - `bt-classic-hfp::hsp` — HSP 1.2 Headset and Audio Gateway facades.
  - `bt-classic-hfp::AudioGateway` — one combined HFP+HSP Audio Gateway over a
    single RFCOMM multiplexer.
  - SDP record macros for both profiles.
- The live interop harness
  `../bt-classic-rs/testing/bt-classic-interop-tests/tests/support/a2dp_hfp.rs`
  already proves the sequence this plan needs: stream A2DP, suspend it, open the
  HFP SLC, run a call over SCO, hang up, resume A2DP, and close the SLC while
  media flows again. HSP has its own live harness in the same directory.
- `../bt-classic-rs/testing/bt-classic-tests/tests/stack_audio_gateway.rs` is the
  closest integration blueprint: it builds a `DefaultAudioGateway` with HFP on
  channel 3 and HSP on channel 4, registers the RFCOMM PSM, and drives both
  profiles through one shared session and one ACL.
- **Prerequisite:** [`PLAN.md`](PLAN.md) item 1 (suspend/resume the A2DP stream)
  must land first. Handset mode pauses music rather than disconnecting it.

## Roles

The board is the **Audio Gateway** for both profiles; the Bluetooth headset is
the Hands-Free (HFP) or Headset (HSP) unit. The PC is the call endpoint: the
headset's earpiece plays the PC's call output, and the headset's microphone
feeds the PC's call input. The board is a bridge, not a phone.

`bt-classic-hfp` exposes the AG role, including AG-initiated SLC discovery, so
a headset that never opens RFCOMM by itself still works.

## Topology

```text
  PC ── USB OUT (speaker) ──────┐
     ── USB IN  (microphone) ───┤
                                ▼
                      ┌───────────────────┐
                      │   Audio router    │
                      │  Music  |  Call   │
                      └───┬───────────┬───┘
                          │           │
             A2DP source  │           │  HFP/HSP AG
                          ▼           ▼
                 SBC → AVDTP/RTP   SCO/eSCO + RFCOMM
                          │           │
                          └──── ACL ───┘
                                │
                       Bluetooth headset
```

## A mode is a routing decision, not a re-pairing

Music and call are not two Bluetooth personalities. The headset stays bonded
and connected on one ACL link; A2DP is **suspended** while SCO/eSCO carries the
call, and resumed afterwards. The mode is the combination of four gates:

| Gate | Music | Call |
|---|---|---|
| USB OUT (speaker) | captured PCM → A2DP ring | captured PCM → HFP/HSP TX ring |
| USB IN (microphone) | alt setting 0 | alt setting 1, fed from HFP/HSP RX ring |
| A2DP | `Streaming` | `Suspended` |
| HFP/HSP | SLC may be open, SCO down | SLC open, SCO up |

This is why the implementation is a small state machine plus a PCM router, not
a USB re-enumeration or a second pairing.

## Switch policy

### Primary trigger: the USB microphone

Enumerate the microphone permanently, with alternate setting 0 as
zero-bandwidth and alternate setting 1 as the stream. The host opens the
microphone only when an application captures — for a softphone, that means a
call is up. `usb_audio` publishes that state with an `AtomicBool`, exactly as
the planned `usb_streaming()` flag for A2DP.

- Microphone opens → request call mode immediately.
- Microphone closes → leave call mode after a hangover (`CALL_HANGOVER`,
  start at 1.5 s) so a device change or a softphone restart does not flap
  A2DP/SCO.
- This needs no host-side software and works with any softphone.

It also has false positives: voice assistants, recording applications, and
some operating systems keep the capture stream open. The override below is the
escape hatch.

### Explicit override

Add a vendor control request (the pattern already proposed for the bond reset
in `PLAN.md` item 3): recipient device, `bmRequestType 0x40`, a request that
carries `0` = auto, `1` = force call, `2` = force music. It is attached to no
interface, so no host driver claims the device, and a one-line `pyusb` script
or a hotkey can drive it. Keep the request layout small and document it.

This is also the seam for a later HID telephony interface. HID is the only
clean way to carry headset button presses (`AT+ATA`, `AT+CHUP`, `AT+CKPD`) back
to the PC and to show call state to the host, but it needs host-side mapping,
so it is out of the MVP.

### Headset-side events

Handle these even when the PC triggered the mode:

- HFP `AT+CHUP` from the hands-free unit makes the AG engine apply
  `CallState::Idle`, which ends SCO. Treat that as “the headset hung up”: leave
  call mode, resume A2DP, and latch call mode off until the USB microphone
  closes and reopens (or the override says otherwise). Otherwise the still-open
  PC microphone would immediately re-enter call mode.
- HSP `AT+CKPD` arrives as `HspEvent::ButtonPressed`. Treat it as a
  hangup when call audio is active, and as an answer request otherwise.
- HFP `AT+ATA` arrives as `CallState::Active`; keep call mode if it is already
  active and treat it as an answer otherwise.

The PC softphone will not know about a headset-initiated hangup without the
optional HID path. Document that limitation.

### User-visible behaviour

- Music: unchanged from today.
- Call: the LED shows a distinct call pattern; A2DP is suspended; the PC's
  microphone is live; the headset earpiece and microphone carry the call.
- End of call: A2DP resumes within a few hundred milliseconds; if resume fails,
  fall back to the existing `disconnect` + retry path.
- Default routing is still the PC's job: the user selects the board's speaker
  and microphone in the softphone.

## Working rules

- Pure logic goes in a hardware-free module and gets host tests in
  `host-tests/src/lib.rs` (add the module with `#[path]`).
- Keep the sans-IO split: record state in `handle_event`, act on the stack from
  `service`.
- `unsafe_code` stays denied; the single interrupt-handler allowance in
  `src/main.rs` is unchanged.
- Before committing: `cargo fmt --check`, `cargo clippy`,
  `cargo build --release`, and `cd host-tests && cargo test`.
- Update the README when behaviour changes. A headset now has two profiles on
  one link, and the “USB speaker only” description is no longer true.

---

## 1. Add the profile dependencies, SDP records, and stack configuration

**Why.** The stack must advertise an HFP Audio Gateway and an HSP Audio Gateway
so a headset discovers the services and opens an SLC. The RFCOMM PSM and SCO
support also have to be enabled before the link arrives.

**Change.**

- `Cargo.toml`: add

  ```toml
  bt-classic-hfp = { path = "../bt-classic-rs/bt-classic-hfp", features = ["defmt"] }
  bt-classic-rfcomm = { path = "../bt-classic-rs/bt-classic-rfcomm", features = ["defmt"] }
  ```

- `src/main.rs`: choose two distinct RFCOMM server channels, for example
  `HFP_SERVER_CHANNEL = 3` and `HSP_SERVER_CHANNEL = 4`, and add both AG
  records to the SDP database:

  ```rust
  const HFP_SERVER_CHANNEL: u8 = 3;
  const HSP_SERVER_CHANNEL: u8 = 4;

  // Keep these equal to
  // `HfpConfig::audio_gateway(HFP_SERVER_CHANNEL).with_wideband(true)`
  // in `src/call.rs`; a host test asserts it.
  const HFP_AG_FEATURES: u16 = 0x0beb;
  const HFP_AG_VERSION: u16 = 0x0106;

  static HFP_AG_RECORD: [ServiceRecord; 1] = *bt_classic_hfp::hfp_audio_gateway_record!(
      HFP_SERVER_CHANNEL,
      HFP_AG_FEATURES,
      HFP_AG_VERSION
  );
  static HSP_AG_RECORD: [ServiceRecord; 1] =
      *bt_classic_hfp::hsp_audio_gateway_record!(HSP_SERVER_CHANNEL);

  static SDP_RECORDS: &[ServiceRecord] = sdp_records![
      bt_classic_a2dp::AUDIO_SOURCE_RECORD,
      HFP_AG_RECORD[0],
      HSP_AG_RECORD[0],
  ];
  ```

  The HFP feature mask and version must match the runtime `HfpConfig`;
  otherwise the SDP record advertises wideband while the engine negotiates
  narrowband. The interop harness uses the same values.

- `StackConfig` in `src/main.rs`: set `accept_incoming_sco: true` (the
  `HfpConfig`/`HspConfig` `accept_sco` defaults stay `true` as well). Keep
  `auto_accept_connections: false` and the existing security policy.
- Set `security: Some(SecurityRequirements::authenticated())` on both
  `HfpConfig` and `HspConfig`. The link already withholds A2DP until
  `security.is_ready()`, and the voice SLCs should match: a headset that opens
  RFCOMM before authentication is told to authenticate first instead of
  starting a call over an unauthenticated link.

- Register the RFCOMM PSM once the controller is ready, before enabling the
  profiles:

  ```rust
  stack.register_psm(bt_classic_rfcomm::PSM, PsmPolicy::manual(672))
  ```

  This is the same PSM the interop harness registers manually. AVDTP uses a
  different PSM and keeps its own registration in `Pipeline::register`.

- Optional: add the Telephony service bit to the class of device. SDP is
  authoritative and the headset does not need it, so keep this out unless a
  real headset filters on it.

**Files.** `Cargo.toml`, `src/main.rs`, `host-tests/Cargo.toml` (for the
feature-mask check), README.

**Tests.** A host test builds
`HfpConfig::audio_gateway(HFP_SERVER_CHANNEL).with_wideband(true)` and asserts
`ag_features() == HFP_AG_FEATURES` and `profile_version() == HFP_AG_VERSION`.
Add `bt-classic-hfp` to `host-tests` for this.

**Risks.** HFP and HSP use different record handles, so the records coexist.
The two server channels must differ or `AudioGateway::new` returns
`InvalidParameter`. Registering the PSM twice is harmless only if the second
call reports “already registered”; do it behind the same `psms_registered`
flag pattern as `Pipeline`.

**Done when.** A headset sees both AG records in an SDP browse, and the log
shows the RFCOMM PSM registered once.

---

## 2. Add the call service (`src/call.rs`)

**Why.** This is the HFP/HSP side of the bridge: one combined Audio Gateway,
the profile preference and fallback, SCO setup, PCM rings, and the 7.5 ms
pacing loop.

**Change.**

- Create `Call` owning `bt_classic_hfp::AudioGateway` plus one `PendingActions`:

  ```rust
  static HFP_TX: StaticCell<[i16; 1024]> = StaticCell::new();
  static HFP_RX: StaticCell<[i16; 1024]> = StaticCell::new();
  static HSP_TX: StaticCell<[u8; 1024]> = StaticCell::new();
  static HSP_RX: StaticCell<[u8; 1024]> = StaticCell::new();

  let hfp = HfpConfig::audio_gateway(HFP_SERVER_CHANNEL).with_wideband(true);
  let hsp = HspConfig::audio_gateway(HSP_SERVER_CHANNEL);
  let gateway = AudioGateway::new(
      hfp,
      hsp,
      PcmBuffers::new(HFP_TX.init([0; 1024]), HFP_RX.init([0; 1024])),
      PcmBuffers::new(HSP_TX.init([0; 1024]), HSP_RX.init([0; 1024])),
  )?;
  ```

  The buffers are borrowed for the lifetime of the facade, so they cannot be
  fields of the same struct. `StaticCell` is the no-`alloc` equivalent of
  `PcmBuffers::leaked`.

- Enable both profiles with `gateway.listen(now)` after `register_psm`.
  `listen_for` would enable only one; the fallback needs both. The combined
  gateway owns one RFCOMM multiplexer and routes inbound DLCs by server
  channel.

- Event routing: pass every core event to `gateway.handle_core_event(now, &event)`
  in `SourceApp::handle_event`, next to `Link` and `Pipeline`. The gateway
  binds to the ACL on `Event::Connected` and routes RFCOMM and SCO itself.
- Add `Call::attach(now, handle, addr)`, called from `SourceApp::service` when
  `link.link_for_profile()` returns, mirroring `Pipeline::attach`. It records
  the secure peer so the prewarm and the AG-initiated SLC use the right
  address, and `Call::reset()` clears it on link loss.

- Service pass, in this order:
  1. `gateway.handle_timeout(now)`.
  2. Drain `gateway.poll_action()` and apply each with
     `action.apply(stack, now, &mut pending)`.
  3. `pending.retry(stack, now)` — `PendingActions` already covers L2CAP, SDP,
     **and** SCO control and sends, so no harness-style `PendingSco` copy is
     needed.
  4. Drain `gateway.poll_event()` into counters and logs.

- SLC policy: HFP preferred, HSP fallback.
  - A headset-initiated SLC is accepted on either channel once `listen` ran.
  - For an AG-initiated SLC, call `connect_hfp` after the link is secure. If
    `AudioGatewayEvent::Hfp(HfpEvent::Error(Error::NotFound))` arrives (no
    Hands-Free record), call `connect_hsp` instead. If HSP also reports
    `NotFound`, log that the peer has no voice profile and stay in music mode.
  - Prewarm the SLC (a couple of seconds after the link is up) behind a
    `PREWARM_SLC` constant, so entering a call does not wait for SDP and
    RFCOMM. Most headsets keep A2DP and HFP SLC open at the same time; if a
    real headset misbehaves, the constant turns it off and the SLC is opened on
    the first call.
  - Record which profile owns the link from `gateway.active_profile()`. SCO
    events go to the profile whose SLC opened first because the core has one
    synchronous link per ACL. When the AG initiates, try HFP first; if the
    headset opens HSP first on its own, use HSP for that link.
  - A failed HFP discovery returns `Err(Error::NotFound)` from
    `handle_core_event` and also emits `HfpEvent::Error`. Record it once and
    fall back to HSP; do not retry `connect_hfp` on every service pass. The
    gateway still accepts an inbound HFP DLC as AG after a failed AG-initiated
    discovery, so a headset that opens its own SLC is not lost.

- Entering a call:
  - HFP: `gateway.hfp().answer(now)`. As AG this applies
    `CallState::Active` and starts SCO setup (`start_ag_audio`). Use
    `gateway.hfp().incoming_call(now, None)` only if the headset should ring and
    the user should answer on the headset.
  - HSP: `gateway.hsp().answer(now)`. As HSP AG this starts SCO.
  - If no SLC exists yet, run the discovery above first and start audio when
    `ServiceLevelConnection` arrives.

- Leaving a call: `gateway.hfp().hang_up(now)` or `gateway.hsp().hang_up(now)`.
  HFP applies `CallState::Idle` and stops SCO; HSP stops SCO. Keep the SLC open
  by default so the next call re-enters quickly; close it on link loss.

- PCM access: use the typed profile views (`gateway.hfp()` / `gateway.hsp()`).
  - The active codec determines the rate. HFP `AudioConnected { codec }`
    reports `Cvsd` (8 kHz) or `Msbc` (16 kHz). HSP is always 8 kHz CVSD.
  - HFP: `gateway.hfp().write_pcm_i16` / `read_pcm_i16` for both codecs. The
    engine converts 16-bit samples to 8-bit on the CVSD send path, so one API
    is enough. The 8-bit accessors are also available.
  - HSP: `gateway.hsp().write_pcm(&[i8])` / `read_pcm(&mut [i8])`.
  - Match the profile from the event (or `active_profile()`) once, then use the
    corresponding view; do not route by the mode gate's original choice.

- Include `gateway.next_deadline()` in `Call::next_deadline()` and
  `Call::handle_timeout` in `SourceApp::handle_timeout`. Missing the deadline
  stalls audio until the next input event; the pacing is 7.5 ms.

- On link loss, `gateway.disconnect(now)` and clear the active profile, codec,
  and routing state.

**Files.** `src/call.rs` (new), `src/main.rs`, `src/app.rs`,
`host-tests/src/lib.rs` if any pure policy is extracted.

**Tests.** Extract the profile preference/fallback decisions into a pure
`VoiceProfile` state machine (`Hfp → Hsp → None`, with retry budgets) and test
it on the host: HFP find, HFP not found → HSP, both not found → none, link
loss resets, no repeated discovery spam. The facade and SCO path are
hardware-only.

**Risks.** The combined gateway contains both engines, so RAM use is higher
than an A2DP-only build; measure with `arm-none-eabi-size` or the linker map.
`poll_action` must be drained per profile. A `SendSco` that is rejected loses
the packet; `PendingActions` queues `WouldBlock`, but a hard error still means
a click. Prewarming the SLC changes headset behaviour; keep the switch.

**Done when.** With a forced call flag, a real headset plays a 1 kHz test tone
through SCO in both HFP and HSP, the A2DP stream is suspended, and the log
reports the profile and codec.

---

## 3. Add the USB microphone to the composite headset function

**Why.** Without a USB input, the PC has no call microphone. The microphone
also provides the primary mode trigger.

**Change.** In `src/usb_audio.rs`:

- Build a second UAC1 function with
  `embassy_usb::class::uac::device::source::AudioSource`, alongside the
  existing `Speaker`. Both functions are part of the same USB device
  configuration; they get separate IADs. Extend `Parts` to carry the
  microphone stream and its `ControlMonitor`.

  ```rust
  pub const MIC_RATE_HZ: u32 = 16_000;   // mSBC-native
  pub const MIC_CHANNELS: usize = 1;
  pub const MIC_PACKET_SAMPLES: usize = MIC_RATE_HZ as usize / 1000;

  static MIC_RATES: [u32; 1] = [MIC_RATE_HZ];
  static MIC_CHANNELS_USB: [AudioChannel; 1] = [AudioChannel::LeftFront];
  ```

  The source declares a 1 ms packet size and has no feedback endpoint; the host
  follows the device's packet rate.

- Publish the microphone's state:

  ```rust
  static MIC_OPEN: AtomicBool = AtomicBool::new(false);
  pub fn mic_streaming() -> bool { MIC_OPEN.load(Ordering::Relaxed) }
  ```

  Set it after `stream.wait_connection()` returns and clear it when
  `write_packet` reports `EndpointError::Disabled`, mirroring the speaker's
  capture loop.

- Add a microphone task to the join in `run`:

  ```rust
  async fn microphone(stream: &mut MicStream) -> ! {
      let mut buffer = [0i16; MIC_PACKET_SAMPLES];
      loop {
          stream.wait_connection().await;
          MIC_OPEN.store(true, Ordering::Relaxed);
          let mut deadline = Instant::now();
          loop {
              deadline += Duration::from_millis(1);
              Timer::at(deadline).await;
              let len = drain_mic(&mut buffer); // 0 => silence
              if let Err(EndpointError::Disabled) =
                  stream.write_packet(i16_bytes(&buffer[..len])).await
              {
                  break;
              }
          }
          MIC_OPEN.store(false, Ordering::Relaxed);
      }
  }
  ```

- Feed it from the call service across executors. The call service runs on the
  main executor and the USB task on `USB_EXECUTOR`, so use a bounded
  `embassy_sync::Channel<CriticalSectionRawMutex, MicChunk, MIC_QUEUE>` (eight
  1 ms chunks is enough). The call service pushes decoded microphone samples;
  the USB task drops the oldest when the queue is full, and writes silence when
  it is empty. A short underrun is inaudible; a blocked IN transfer is not.

- Keep the advertised rate at 16 kHz. It is native for mSBC and a 2×
  interpolation for CVSD/HSP. If a softphone rejects 16 kHz, add 48 kHz later
  and resample, but test the common case first.

**Files.** `src/usb_audio.rs`, `src/main.rs`, `src/call.rs`.

**Tests.** The conversion is host-tested in item 4; enumeration and pacing are
hardware-only.

**Risks.** Two audio functions on one device may appear as two audio devices
on some hosts, or Windows may attach differently than Linux. Test on the target
hosts. The control buffer is already large enough for a mono Feature Unit
assertion. `MAX_PACKET_BYTES` for the microphone is 34 bytes; the RP2350 device
controller has enough endpoints (OUT speaker, IN feedback, IN microphone).
The configuration descriptor buffer is 512 bytes in `usb_task`; two audio
functions plus the rest may approach it, so raise `CONFIG_DESCRIPTOR` to 1024
if `Builder` panics or the descriptor is truncated.

**Done when.** `arecord -l` / the Windows sound panel shows a 16 kHz mono
microphone next to the 48 kHz stereo speaker, and opening it sets
`mic_streaming()`.

---

## 4. Convert between USB PCM and speech PCM (`src/speech.rs`)

**Why.** USB is 48 kHz interleaved stereo; HFP is mono 8 kHz (CVSD) or 16 kHz
(mSBC); HSP is mono 8 kHz. A plain cubic resampler is not band-limited, so
48 → 8 kHz with it would alias badly. Speech output also needs a downmix from
stereo to mono.

**Change.**

- Add a pure module with:

  ```rust
  pub enum SpeechRate { Narrowband = 8_000, Wideband = 16_000 }

  pub struct Downsampler { /* source 48 kHz stereo -> target mono */ }
  impl Downsampler {
      pub const fn new(target: SpeechRate) -> Self;
      /// Interleaved stereo 48 kHz in, mono at the target rate out.
      pub fn process(&mut self, input: &[i16], output: &mut [i16]) -> usize;
      pub fn reset(&mut self);
  }

  pub struct Upsampler { /* mono 8/16 kHz -> mono 16 kHz USB mic */ }
  impl Upsampler {
      pub const fn new(source: SpeechRate) -> Self;
      pub fn process(&mut self, input: &[i16], output: &mut [i16]) -> usize;
      pub fn reset(&mut self);
  }
  ```

- 48 → 16 is a decimation by 3; 48 → 8 is a decimation by 6. Implement a small
  stateful FIR low-pass (a windowed-sinc with a few taps, or a two-stage
  3× then 2× decimator) and keep the phase across USB packets. The cubic path
  in `src/resample.rs` stays for A2DP's 48 ↔ 44.1 case; do not reuse it here.
  A simple boxcar is acceptable for the first spike, but expect aliasing on
  sibilants; the FIR is the real implementation.
- The microphone direction is 8/16 kHz mono → 16 kHz mono. A linear or
  polyphase interpolator is enough; the host consumes 1 ms packets and will
  not notice a slight group delay.
- Handle a mono host stream duplicated to both USB channels by averaging L/R;
  handle a silent or short chunk without indexing past the input.

**Files.** `src/speech.rs` (new), `src/call.rs`, `host-tests/src/lib.rs`,
`host-tests/Cargo.toml` only if the tests need it (they should not).

**Tests.** Host tests:
- A 1 kHz stereo sine at 48 kHz comes out of the 8 kHz downsampler as a 1 kHz
  mono sine with the expected amplitude (within tolerance).
- The same at 16 kHz.
- Chunk boundaries do not change the output compared with one large call.
- A DC input stays DC; an all-zero input stays silent.
- The upsampler turns 8 kHz and 16 kHz input into a 16 kHz stream of the
  expected length and pitch.
- Buffers shorter than the worst-case output never panic; the return value is
  the number of samples written.

**Risks.** The filter state must be reset when a call starts or the codec
changes, or the first packet carries the previous call's tail. The CPU cost is
small at these rates, but measure the call path's service time; it shares the
main executor with SBC encoding in music mode (they do not run at the same
time, which helps).

**Done when.** A tone looped through USB → downsampler → SCO → headset →
microphone → upsampler → USB comes back at the right pitch and without
clicks at packet boundaries.

---

## 5. Add the mode gate and wire it into `SourceApp`

**Why.** This is the actual “switch”: deciding when to suspend A2DP and start
SCO, and when to reverse it.

**Change.**

- Add a pure `src/call_mode.rs`:

  ```rust
  pub enum Mode { Music, Call }
  pub enum Action { None, Enter, Leave }
  pub enum Force { Auto, Call, Music }

  pub struct ModeGate {
      mode: Mode,
      force: Force,
      mic_open: bool,
      idle_since: Option<Instant>,
      headset_hangup: bool,
  }

  impl ModeGate {
      pub const fn new() -> Self;
      pub fn set_mic_open(&mut self, open: bool, now: Instant);
      pub fn set_force(&mut self, force: Force, now: Instant);
      pub fn on_headset_hangup(&mut self, now: Instant);
      pub fn poll(&mut self, now: Instant) -> Action;
      pub fn mode(&self) -> Mode;
      pub fn next_deadline(&self) -> Option<Instant>;
  }
  ```

  Rules:
  - `force == Call` enters immediately; `force == Music` leaves immediately.
  - `force == Auto` enters when the microphone is open.
  - Leaving on a closed microphone waits `CALL_HANGOVER` (1.5 s, a pure
    constant).
  - A headset-initiated hangup latches `headset_hangup`; auto mode stays in
    Music until the microphone closes and reopens, or `force` changes. This
    prevents a headset hangup from being undone by the PC's still-open mic.
  - `next_deadline()` returns the hangover deadline while waiting to leave.

- `SourceApp` owns `ModeGate` and `Call`. In `service`, before the pipeline:
  - Feed `usb_audio::mic_streaming()` to `set_mic_open`.
  - Feed the vendor request’s value (an `AtomicU8`) to `set_force`.
  - On `Action::Enter`: `self.pipeline.suspend(now)` (PLAN item 1),
    `self.call.enter(now, stack)`, and mark the router.
  - On `Action::Leave`: `self.call.leave(now)`, then
    `self.pipeline.resume(now)`. If resume fails, use the pipeline’s existing
    `disconnect` + `retry_at` path.
  - When the call facade reports `CallState::Idle` or `AudioDisconnected`
    without the gate asking for it, call `gate.on_headset_hangup(now)` and
    leave.

- Route the single USB capture queue to exactly one consumer. Both `Pipeline`
  and `Call` can hold a `usb_audio::Receiver` handle (the queue is shared and
  `try_receive` takes `&self`), but only the owner drains it:
  - In call mode, `Pipeline::service` must not drain or discard the queue;
    otherwise it steals the call's packets. Add a `feed_from_usb: bool`
    parameter (or an `AudioOwner` enum) to `Pipeline::service`, and only call
    `drain_usb` when it is the owner.
  - In music mode, `Call` must not drain either.
  - On entering call mode, drain any stale music chunks before routing to the
    HFP ring; on leaving, reset the speech converters and the pipeline’s
    prefill state.

- `next_deadline()` must include `gate.next_deadline()` and
  `call.next_deadline()`; `handle_timeout()` must call `call.handle_timeout`.
  The 7.5 ms SCO pacing is the tightest deadline in the system.

- `Pipeline::attach` only acts in `SourceState::Idle`, so it will not reopen
  A2DP while suspended. Still gate the call to `attach` on
  `gate.mode() == Music` for clarity and to avoid reconnecting during a call
  when the state is Idle after a failure.

**Files.** `src/call_mode.rs` (new), `src/app.rs`, `src/pipeline.rs`,
`src/usb_audio.rs`.

**Tests.** Host tests for `ModeGate`: mic open enters; a short close does not
leave; the hangover leaves; force Call enters with a closed mic; force Music
leaves with an open mic; a headset hangup latches until the mic reopens;
`next_deadline` is the hangover instant; mode changes are one action each.

**Risks.** The trigger is the OS’s capture stream, which is not exactly “a call
is up”. Keep the force override and the hangover. Do not let `Pipeline::drain_usb`
discard packets while the call owns them; this is the easiest bug to introduce.

**Done when.** Opening the microphone in a softphone suspends A2DP, brings up
SCO, and routes audio both ways; closing it resumes A2DP; the forced override
works in both directions.

---

## 6. Keep a voice-only headset usable

**Why.** The current link treats a permanent A2DP setup failure as “this peer
cannot carry audio” and drops it. An HFP-only or HSP-only headset would be
found by the inquiry (it advertises the audio major class) and then rejected,
even though it can carry calls.

**Change.**

- `SourceApp::service`, on `Failure::Permanent`: if `Call::has_voice_profile()`
  (an SLC is connected, or HFP/HSP discovery succeeded), log that A2DP is
  unavailable and keep the link; otherwise keep the current
  `link.on_profile_failure(now)` behaviour.
- `Call::has_voice_profile()` is true once either profile has reached
  `ServiceLevelConnection`, or the prewarm discovery found a record. If the
  prewarm is disabled, an A2DP-only device that fails A2DP is still dropped;
  that is acceptable.
- On link loss, clear the call state; do not keep a stale profile.
- `flush_bond` must be deferred during a call too:
  `self.link.flush_bond(self.pipeline.streaming() || self.call.audio_active())`.
  Otherwise a pending bond erase/save can stall the core for tens of
  milliseconds in the middle of SCO audio.

**Files.** `src/app.rs`, `src/call.rs`, `src/link.rs`.

**Tests.** Host-test the pure decision “keep the link for voice” with synthetic
profile results; the rest is hardware-only.

**Risks.** Prewarming the SLC is what makes this reliable; without it, A2DP
fails before the voice profile is known. A headset that announces A2DP in SDP
but rejects AVDTP and has no HFP is dropped as before, which is correct.

**Done when.** An HFP-only headset pairs, stays connected, and makes calls; an
HSP-only headset falls back and makes calls; a plain speaker still plays music
and is still dropped if it refuses A2DP.

---

## 7. Steer the USB rate loop on the active ring

**Why.** The current loop steers the host on the A2DP PCM ring. In call mode
that ring is suspended and meaningless, while the HFP/HSP TX ring is the real
plant. Leaving the host at the nominal rate lets the two clocks drift; over a
long call the speech ring underruns or overruns.

**Change.**

- Choose one unit for the level published to `usb_audio`: PCM frames at
  48 kHz. `feedback.rs` currently counts SBC frames (128 PCM frames each), so
  either convert the level to that unit or add a PCM-frame variant; whichever
  is chosen, both modes must use the same unit and the same target unit.
  - A2DP: `source.buffered_frames() * 128` (one SBC frame is 128 PCM frames).
  - HFP: `tx_samples * (48_000 / rate)` (8 kHz: ×6, 16 kHz: ×3).
  - HSP: `tx_samples * 6`.
- Keep the A2DP target at `TARGET_FRAMES * 128` (1,280 PCM frames, about
  26.7 ms) and add a speech target of about 30 ms
  (`SPEECH_TARGET_PCM_FRAMES = 1_440`) in the call service. If `feedback.rs`
  stays in SBC frames, divide the speech level by 128 before calling it; the
  division is coarse for a 60-sample ring, so a PCM-frame variant is cleaner.
  The loop’s arithmetic is unchanged; only the level and target change.
- Make the owner exclusive: `usb_audio::set_feedback_active(true)` when either
  the pipeline or the call is feeding, and the owner calls
  `set_buffered_frames(...)` each pass. Reset the smoothing level when the
  owner changes so the first feedback packet after a switch does not jump.
- On entry, prefill the HFP TX ring to roughly the target *after*
  `AudioConnected`: codec selection clears both rings, so anything written
  before that is lost. The facade only sends when a full packet is buffered,
  so do it before the first pacing deadline.

**Files.** `src/usb_audio.rs`, `src/feedback.rs` (small unit conversion),
`src/pipeline.rs`, `src/call.rs`, `host-tests/src/lib.rs`.

**Tests.** Extend `feedback.rs` tests for the PCM-frame unit and the speech
target; a host test asserts that 240 samples at 8 kHz map to 1_440 PCM frames
and 480 at 16 kHz map to the same.

**Risks.** Don’t double-report the level: if both the pipeline and the call
write `BUFFERED_FRAMES`, the loop sees a mix of two different plants. Use an
explicit owner flag or separate atomics and a selector.

**Done when.** A ten-minute call shows a steady speech ring, no feedback
saturation, and no periodic underruns in the stats line.

---

## 8. LED, logging, and the stats line

**Why.** The board now has a third interesting state (call audio) and a new
failure mode (no voice profile, SLC failure, SCO rejection).

**Change.**

- `src/status.rs`: add a `CALL` pattern (for example a double blink or a fast
  pulse). `SourceApp` sets it while `Call::audio_active()`; otherwise the
  existing `STREAMING`/link state wins. Keep the state-to-pattern mapping pure
  and host-testable, as PLAN item 4 proposes.
- Log once at `info!`:
  - RFCOMM PSM registration.
  - SLC opened, with the profile (HFP/HSP) and the peer address.
  - HFP codec selected (`Cvsd`/`Msbc`) and the SCO link type.
  - Profile fallback and the reason (`NotFound`, SCO failure).
  - Call enter/leave and the trigger (mic, force, headset).
- Count `HfpEvent::PcmUnderrun`/`PcmOverrun` and the HSP equivalents; include
  them, the active profile, the codec, and the speech ring level in the
  existing 60 s stats line.
- Keep the “A2DP suspended for a call” and “A2DP resumed” transitions in the
  log; they are the first thing to check in a field report.

**Files.** `src/status.rs`, `src/app.rs`, `src/call.rs`,
`src/pipeline.rs`.

**Tests.** The pure pattern mapping, if it moves out of `status.rs`.

**Risks.** None; cosmetic, but check the CYW43 LED is still owned by this
application.

**Done when.** The LED distinguishes music streaming, idle-connected, and call
audio, and one stats line tells you profile, codec, ring level, and
underruns/overruns.

---

## 9. Host-side control (optional, after the MVP)

**Why.** The microphone trigger is automatic but not always right. A headset
button should be able to answer/hang up, and a user should be able to force the
mode when a softphone keeps the capture stream open.

**Change.**

- Vendor request, as described in “Switch policy”: `bmRequestType 0x40`,
  recipient device, `wValue`/`wIndex` carrying `Auto`/`Call`/`Music`. Handle it
  in `control_out` on the `Handler` already passed to `Builder::handler`.
  Document a `pyusb` one-liner.
- Optional HID telephony interface: an input report for call state and an
  output report for hook switch, with the standard Telephony usage page. Relay
  `AT+ATA`/`AT+CHUP`/`AT+CKPD` to the host and host commands back to the
  facade. This is a separate project; do not block the MVP on it.
- If HID is added, the vendor request can stay as a debug/backdoor path.

**Files.** `src/usb_audio.rs` or a new `src/vendor.rs`, README.

**Tests.** Host tests cannot exercise USB control requests; document the
`pyusb` call and verify it on hardware.

**Risks.** Descriptor/handler changes are the most host-visible part of the
work. Keep the vendor request attached to the device, not to an interface, so
no driver claims the board.

**Done when.** A one-liner forces call mode and back, and the LED/log follow.

---

## 10. Documentation and host tests

**Change.**

- README:
  - The board is now a USB headset (speaker + microphone), not a speaker only.
  - The one-link, two-profile model, and why A2DP is suspended rather than
    disconnected.
  - How to trigger handset mode (mic / vendor request), and the headset
    button limitation.
  - The HFP-preferred/HSP-fallback policy and the prewarm constant.
  - One bond, one peer; a separate music speaker and call headset are not
    supported yet.
  - Codec notes: CVSD is the baseline; mSBC is negotiated when both sides
    advertise it; HSP is always narrowband.
- `PLAN.md`: link to this document in the roadmap.
- `host-tests/src/lib.rs`: add `call_mode`, `speech`, and any extracted
  `voice_profile` module by `#[path]`.
- Consider an upstream **live interop** test for the combined HFP+HSP AG role.
  The sans-IO two-stack test
  `../bt-classic-rs/testing/bt-classic-tests/tests/stack_audio_gateway.rs`
  already exercises both engines in one gateway, and the live harnesses
  exercise HFP AG and HSP AG separately; a live combined role would close the
  last gap for the profile-selection policy.

**Files.** `README.md`, `PLAN.md`, `host-tests/src/lib.rs`,
`host-tests/Cargo.toml`, optionally `bt-classic-rs/testing`.

**Tests.** `cd host-tests && cargo test`.

**Done when.** The docs describe what the board does without a reader having to
infer it from the code, and the new pure modules have tests.

---

## Suggested order

| Milestone | Items | Rationale |
|---|---|---|
| M1 – voice spike | 1, 2 (forced call, CVSD only), 8 | Proves the controller, SCO, SDP, and a real headset before touching USB. |
| M2 – automatic switch | 3, 4, 5 | The actual bridge: mic, routing, conversion, suspend/resume. |
| M3 – robustness | 6, 7, mSBC, 8 | HFP-only and HSP-only headsets, drift, long calls. |
| M4 – control/polish | 9, 10, optional multi-bond | Host override, HID, docs. |

Each milestone should land as its own commit with the README updated and the
host tests extended where the change is pure.

## Hardware validation checklist

Run after M1 and again after M2/M3:

1. Pair an A2DP+HFP headset: bond stored, address logged, survives a reboot.
2. Music plays as before; open the microphone in a softphone: A2DP logs
   suspend, SCO comes up, audio flows both ways.
3. Hang up in the softphone: SCO goes down, A2DP resumes within a few hundred
   milliseconds, music continues.
4. Hang up from the headset (`AT+CHUP` or `AT+CKPD`): the board leaves call
   mode, resumes A2DP, and does not re-enter until the microphone closes and
   reopens.
5. HFP-only headset: stays connected, HFP used, A2DP not required.
6. HSP-only headset: HSP SLC and SCO used, A2DP not required.
7. HFP headset with mSBC: log shows 16 kHz; audio works; force a CVSD fallback
   and confirm it still works.
8. Ten-minute call: no underruns in the stats line, speech ring steady, no
   feedback saturation.
9. Reconnect: headset off/on, board reconnects and makes a call without
   re-pairing.
10. USB enumeration on Linux, Windows, and macOS: one device with a 48 kHz
    stereo speaker and a 16 kHz mono microphone (or two functions the host
    groups; record what each OS does).
11. Music playing when a call starts: no stale audio on resume, no AVDTP
    renegotiation storm.
12. A pending bond write during a call: flash is not touched while SCO is
    active.
13. Second device tries to connect while in a call: refused, call continues.

## Risks

| Risk | Impact | Mitigation |
|---|---|---|
| CYW43439 SCO/eSCO or mSBC incompatibility | No call audio on real hardware | M1 spike with CVSD first; mSBC is negotiated only when both sides advertise it; HSP/CVSD is the floor. |
| A2DP suspend/resume regressions | Music does not resume, or the sink renegotiates | Land `PLAN.md` item 1 first; keep the existing disconnect/retry fallback. |
| Two UAC functions enumerate oddly | Host shows two audio devices or misses the mic | Test the three hosts; the mic is one IAD/one interface pair; document the OS behaviour. |
| Main-executor jitter | SCO packets are late, audio stutters | Include `gateway.next_deadline()`; keep the call service pass short; SBC encoding and SCO never run at the same time. |
| Both profiles open | SCO routed to the wrong engine | Use `active_profile()` for PCM; log a warning if both are connected (the first SLC owns SCO). |
| A2DP-only failure classification | An HFP-only headset is dropped | Keep the link when a voice profile is connected (item 6). |
| Flash write during SCO | Tens of milliseconds of silence | Gate `flush_bond` on `streaming() || audio_active()`. |
| Sample-rate drift | Ring underruns after several minutes | Steer the USB feedback loop on the active ring (item 7); size the rings for ~30 ms. |
| Single bond | Cannot remember a music speaker and a call headset separately | Document the limitation for the MVP; two records keyed by role is a later change to `BondStore`. |
| RAM | HFP+HSP engines, PCM rings, MSBC encoder/decoder | Measure with the linker map; the Pico 2 W has 520 KB, but keep the option of HFP-only or a build feature. |
| RFCOMM frame size | `+CIND` does not fit the default 127-byte frame | `HfpConfig` already sets 512; the shared session uses the HFP config. |
| SDP feature drift | Wideband advertised but not negotiated | Host test comparing `ag_features()`/`profile_version()` to the record constants. |

## Open questions

- Which headset(s) and softphone(s) are the target? That decides how much mSBC
  work is worth doing in M3.
- Same headset for music and calls, or a separate call headset? If separate,
  the one-bond design needs to change before the feature is useful.
- Which hosts must work (Linux/Windows/macOS)? This decides whether the
  two-function USB layout needs adjusting.
- Should the microphone be always enumerated, or behind a build feature for
  users who only want music? Always-on is simpler and matches commercial
  dongles.
- Is a board button wanted, and which pin is free? It is a useful fallback if
  the OS keeps the capture stream open.
- Should headset buttons reach the PC (HID), or is “hang up locally and resume
  music” enough for the first release?
