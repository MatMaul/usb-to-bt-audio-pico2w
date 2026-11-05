# Plan: what is left to do

This is the working plan for `usb-to-bt-audio-pico2w` after the first two rounds
of hardening. It assumes the reader can build the firmware, run the host tests,
and flash a board (see the README). Handset mode (HFP with HSP fallback) is
planned separately in [`PLAN_HFP.md`](PLAN_HFP.md).

## Where we are

Done and committed:

- **Link policy** (`src/link.rs`, `src/target_policy.rs`): a bonded speaker that
  stops answering is abandoned after a minute instead of being paged forever,
  inbound links are only accepted from the bonded speaker, a failed `Disconnect`
  is retried, and every inquiry result is logged with its class of device.
- **Failure classification** (`src/classify.rs`): a setup failure is only final
  when the peer objects to the configuration itself, not when it is merely busy.
- **Rate feedback** (`src/feedback.rs`, `src/usb_audio.rs`): the loop only steers
  while a stream feeds the ring, runs on absolute deadlines, and smooths in
  1/256-frame units.
- **Audio path** (`src/pipeline.rs`, `src/resample.rs`): 44.1 kHz sinks get
  resampled audio, a new stream drops audio captured for the previous one, and
  packets carry three SBC frames to trim latency.
- **Host tests** (`host-tests/`): 27 tests over the pure modules.

Remaining work is below, roughly in priority order. Every item names the files it
touches, how it is tested, and what could go wrong.

## Working rules

- Pure logic goes in a hardware-free module and gets host tests in
  `host-tests/src/lib.rs` (add the module there with `#[path]`).
- Anything touching the stack must keep the sans-IO split: record state in
  `handle_event`, act on the stack from `service`.
- Before committing: `cargo fmt --check`, `cargo clippy`, `cargo build
  --release`, and `cd host-tests && cargo test`. Update the README when
  behaviour changes.
- `unsafe_code` is denied at the crate level; keep it that way.

---

## 1. Suspend and resume the A2DP stream when the host stops playing

**Why.** When the host pauses, the UAC alternate setting goes to zero and
`usb_audio::capture` goes back to `wait_connection()`, but nothing tells the
pipeline. `A2dpSource` stays in `Streaming`, `poll_media` keeps advancing its
pacing deadline and only emits a single underrun, so the sink is left with a
stream that never ends. Sinks that keep the AVDTP stream busy refuse a second
source, and on resume the RTP timestamp has a large gap.

**Change.**

- Publish the USB side's state: an `AtomicBool` in `usb_audio` set after
  `stream.wait_connection()` returns and cleared when `read_packet` yields
  `EndpointError::Disabled` (and on the error paths). Expose it as
  `usb_audio::usb_streaming()`.
- Add a pure `src/stream_gate.rs`:

  ```rust
  pub enum GateAction { None, Suspend, Resume }

  pub struct StreamGate {
      usb_active: bool,
      suspended: bool,
      idle_since: Option<Instant>,
  }

  impl StreamGate {
      pub const fn new() -> Self;
      /// USB alt setting changed. Returns what the pipeline should do.
      pub fn on_usb(&mut self, active: bool, now: Instant) -> GateAction;
      /// The facade's own state, so a sink-initiated suspend is not undone.
      pub fn on_state(&mut self, streaming: bool);
      /// Fires when the idle grace period ends.
      pub fn next_deadline(&self) -> Option<Instant>;
  }
  ```

  Suspend only after `IDLE_GRACE` (start at 200 ms) so a seek or a track change
  does not flap the AVDTP state; resume immediately. Do not resume a stream the
  sink suspended on its own.
- `Pipeline` owns a `StreamGate`: feed it `usb_audio::usb_streaming()` in
  `service`, call `source.suspend(now)` / `source.resume(now)` on the action,
  log failures at `debug!`, and include `gate.next_deadline()` in
  `next_deadline()`. If `resume` fails, fall back to the existing
  `source.disconnect()` + `retry_at` path.
- The P2 rule that flushes the capture queue and resets the resampler when a
  stream starts already covers the stale-audio case on resume, so nothing else
  is needed there.

**Files.** `src/usb_audio.rs`, `src/stream_gate.rs` (new), `src/pipeline.rs`,
`src/main.rs`, `host-tests/src/lib.rs`, README ("How it fits together").

**Tests.** Host tests for `StreamGate`: no suspend before the grace period, one
suspend after it, immediate resume, no resume when the sink suspended first, and
a pause/resume burst settling without a second suspend.

**Risks.** A few sinks mishandle AVDTP Suspend/Resume and renegotiate; if that
shows up, keep a `SUSPEND_ENABLED` constant to switch the behaviour off without
reverting the refactor. Watch for suspend/resume ping-pong when the host's
alternate setting toggles.

**Done when.** Pausing in the host logs a suspend, the speaker shows paused
rather than playing silence, resuming restarts cleanly, and an hour of
play/pause cycling produces no glitch or renegotiation storm.

---

## 2. Self-heal when the controller never initializes

**Why.** `SourceApp::finished()` stops the runner for good after `INIT_ATTEMPTS`
failures. The LED blinks FAILED, but only a power cycle brings the board back.

**Change.**

- On giving up, ask for a reset instead of parking. `Watchdog::trigger_reset()`
  exists and needs no unsafe: have `watchdog_task` poll a small
  `recovery::reset_requested()` flag each second and trigger the reset.
- Protect against a reset loop. `Watchdog::scratch(0)` survives a watchdog
  reset: increment it before each recovery reset, and if it exceeds three
  consecutive failures stay in FAILED and stop resetting (the LED says "power
  cycle me"). Clear the counter on `Event::Ready`.
- Set `self.ready = false` on `Event::InitFailed` so the link does not page a
  controller that is being reset (also fixes the silent-retry item below).

**Files.** `src/app.rs`, `src/main.rs`, `src/recovery.rs` (new, tiny),
`src/status.rs`, README ("Behaviour notes").

**Tests.** The attempt/scratch decision can live in a pure helper and be tested
on the host; the reset itself is hardware-only.

**Risks.** A boot loop is worse than a dead board; the scratch counter is the
guard. Confirm `scratch` is not cleared by the reset you trigger (it is a
persistent register on this family).

**Done when.** A controller that fails init once and then works recovers without
touching the board, and a truly dead controller ends in FAILED after three
resets.

---

## 3. Deliberate bond reset ("forget the speaker")

**Why.** The give-up path finds a new speaker when the old one is *away*, but
there is no way to forget a speaker that still authenticates — for example when
both speakers are on and you want the other one.

**Change.**

- Add a vendor control request. `embassy_usb::Builder::handler(&mut dyn Handler)`
  accepts a handler for requests the stack does not claim: match a vendor
  request (`bmRequestType` `0x40`, `bRequest` `0x01`, recipient device) in
  `control_out` and set an `AtomicBool`. It is vendor-specific and attached to
  no interface, so no host driver claims the device because of it.
- `BondStore::clear()`: erase both bond sectors and reset `active`/`sequence`
  (also add a negative record if you prefer to keep the erase cost off the
  pairing path).
- `Link`: when the flag is seen in `service` and no stream is playing,
  `bonds.clear()`, `security.reset()`, drop the link, and forget the target
  (`TargetPolicy::forget()`, which clears `bonded`/`target` and the reject list),
  then inquire again. Log at `info!`.
- Document the request in the README next to the bonding section.

**Files.** `src/bond.rs`, `src/target_policy.rs`, `src/link.rs`, `src/main.rs`,
`src/vendor.rs` (or `usb_audio.rs`), `host-tests/src/lib.rs`, README.

**Tests.** `TargetPolicy::forget` and the "newest record wins / cleared sectors"
selection logic (extract it from `BondStore::load` into a pure function so it can
be tested with synthetic records).

**Risks.** Descriptor/handler changes are the most host-visible part of this
work; keep the request vendor-specific and the interface count unchanged.
Erasing two sectors stalls the core tens of milliseconds — only do it while no
stream is playing, like `flush_bond`.

**Done when.** A one-liner (a Python `pyusb` script or `hidapitester`-style
call) forgets the bond, and the board pairs with the next speaker in range.

---

## 4. LED should distinguish streaming from merely connected

**Why.** The LED is solid as soon as the ACL link is up, which is exactly when
nothing is playing yet and when the A2DP stream has failed.

**Change.** Add `status::STREAMING`; `app.rs` publishes
`if pipeline.streaming() { STREAMING } else { link.led() }` (a failed controller
still wins). Pattern: solid = streaming, slow pulse = connected but idle, the
existing blinks otherwise. Keep the state-to-pattern mapping a pure function so
it can be host-tested.

**Files.** `src/status.rs`, `src/app.rs`, `host-tests/` if the mapping moves out.

**Risks.** None; purely cosmetic, but check the CYW43 LED is not being
reconfigured by the WiFi side.

**Done when.** The LED is solid only while audio is actually flowing.

---

## 5. Observability

**Why.** The 60 s stats line reports queue drops only; ring overruns and
underruns are `debug!` lines, and the line is only emitted when some other
deadline wakes the runner.

**Change.**

- Count `A2dpEvent::PcmUnderrun` / `PcmOverrun` in `Pipeline` and print them with
  the buffered level and queue drops.
- Add `stats_due` to `Pipeline::next_deadline()` so the line appears every 60 s.
- Log the negotiated SBC configuration on `Configured`
  (`codec.sbc.bitpool`, blocks, subbands, channel mode — `CodecConfig::sbc` is
  public). Bitpool is what actually decides the audio quality.
- Optionally log when the feedback adjustment saturates at
  `MAX_ADJUST_PPM` for several periods, which points at a clock problem.

**Files.** `src/pipeline.rs`, `src/usb_audio.rs`.

**Tests.** None needed.

**Done when.** One stats line per minute tells you state, ring level, bitpool,
underruns, overruns, and drops.

---

## 6. Give each board a unique USB serial number

**Why.** Every board ships `"0001"`; two boards on one host collide on
VID/PID/serial.

**Change.** `Config::serial_number = Some(embassy_rp::uid::uid_hex())`.
On RP235x this reads the OTP chip ID (the same value the bootrom advertises),
returning a `&'static str`, so no formatting buffer is needed.

**Files.** `src/main.rs`.

**Tests.** None.

**Risks.** `uid_hex()` takes a `LazyLock` on first use; call it during init, not
from an interrupt.

**Done when.** Two boards show distinct serials in `lsusb -v`.

---

## 7. Stop failing silently in retry paths

**Why.** Two retries loop without saying anything: `Pipeline::register` retries
`register_psm` every pass forever, and `app.rs` keeps `ready = true` after an
init failure so the link pages a controller that is resetting.

**Change.** Log `register_psm` failures once at `warn!` (keep retrying), and
clear `ready` on `Event::InitFailed` (also part of item 2).

**Files.** `src/pipeline.rs`, `src/app.rs`.

**Tests.** None.

**Done when.** A PSM registration failure is visible in the log, and no paging
happens across an init failure.

---

## 8. Small cleanups

- `status::set` does a load before storing; the load buys nothing.
- `usb_audio::publish` zero-fills a ~200-byte `Chunk` per millisecond and copies
  it through the channel. A byte ring plus one `i16` conversion into the encoder
  scratch would remove the zeroing and one copy. Low priority, measure first.
- Extract "pick the newest of the two bond sectors" from `BondStore::load` into a
  pure function and test ties, CRC failures, and an erased sector.

---

## 9. Optional: a better resampler

The cubic interpolator is flat in the passband and chunk-independent, but it is
not band-limited, so content above ~22 kHz can alias slightly when going
48 → 44.1 kHz. If that ever becomes audible, replace it with a 147-phase,
8-tap windowed-sinc polyphase filter whose coefficients are generated at build
time (`build.rs`, floats allowed there) into `OUT_DIR` and included. Keep the
cubic path behind a feature flag for A/B testing, and extend the host tests with
passband flatness and stopband attenuation checks. This is an optimisation, not
a bug fix.

## 10. Explicit non-goals

- AVRCP (absolute volume, media keys). It needs an AVCTP channel plus a target
  role and its own state machine; a sizeable project on its own.
- AAC, aptX, LDAC. SBC is the mandate; the other codecs need their own encoders.
- Multiple simultaneous speakers.

---

## Suggested order

| Milestone | Items | Rationale |
|---|---|---|
| M1 – correctness | 1, 2, 7 | Fixes real misbehaviour on real speakers; no new protocol surface. |
| M2 – usability | 3, 4, 6 | Makes the board manageable without reflashing and identifiable on a host. |
| M3 – insight | 5, 8 | Cheap, and makes later field reports actionable. |
| Optional | 9, 10 | Only with a concrete reason. |

Each milestone should land as its own commit with the README updated and the
host tests extended where the change is pure.

## Hardware validation checklist

Run after M1 and M2 on a real speaker (and on the sibling
`bt-a2dp-sink-pico2w` board, which is a known-good sink):

1. First-run pairing: bond stored, address logged, survives a reboot.
2. Speaker off at boot: board pages, gives up after about a minute, then finds a
   second speaker in pairing mode. Old bond still preferred when it returns.
3. Pause/play in the host: suspend and resume in the log, no glitch or stale
   audio on resume.
4. Ten minutes of continuous playback: no underruns in the stats line, ring level
   steady, feedback not pinned at a clamp.
5. 44.1 kHz-only sink: correct pitch and duration.
6. Second device attempts to connect while streaming: refused, board keeps
   playing.
7. Bond reset request: board forgets, re-pairs with a different speaker.
8. Reboot with the speaker off and on repeatedly: no stuck CONNECTED LED, no
   phantom link.
