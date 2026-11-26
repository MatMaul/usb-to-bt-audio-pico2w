# usb-to-bt-audio-pico2w

A USB audio to Bluetooth Classic **A2DP source** for the Raspberry Pi Pico 2 W:
the board enumerates as a USB speaker, the host streams 48 kHz stereo PCM to it,
and it forwards that audio to a Bluetooth speaker or a pair of headphones as an
A2DP source, encoding SBC.

- Bluetooth host stack: [`bt-classic-rs`](../bt-classic-rs) (sans-IO core plus
  the `A2dpSource` facade), driven by `bt-classic-embassy`.
- Controller: the CYW43439 that the Pico 2 W shares with WiFi, reached through
  [`cyw43`](../embassy/cyw43) with its `bluetooth` feature.
- USB device: `embassy-usb`'s UAC1 speaker class on the RP2350's full-speed
  device controller (`src/usb_audio.rs`).

The board also advertises an HFP **Audio Gateway** (RFCOMM channel 3) and an
HSP **Audio Gateway** (channel 4) next to the A2DP source, so a headset can use
it for calls. M1 is the voice bring-up: the USB side is still a speaker only,
there is no USB microphone yet, and the call path is enabled with the
`FORCE_CALL` switch in `src/call.rs` rather than by a softphone. See
[Handset mode](#handset-mode-m1-bring-up).

## Wiring

Nothing to wire. The USB port carries both power and the audio stream, and the
Bluetooth link uses the module's own antenna.

Pins 23, 24, 25 and 29 are reserved for the CYW43; `PIO0` and `DMA_CH0`/`CH1`
carry its SPI link.

## Pairing and connecting

A source has to find its own sink, and a speaker never pages a source it has
never met. The board therefore works in two phases:

1. **First run.** No bond is stored, so the board runs an inquiry and picks the
   first device that advertises the Audio/Video major class with an audio
   service class, then pages it and pairs with Just Works. Put the speaker in
   pairing mode before powering the board.
2. **Afterwards.** The link key and address are stored in the last two flash
   sectors, so every later boot pages the known speaker directly, with no scan
   and no pairing. The speaker just has to be on.

Paging the stored address retries every few seconds, so turning the speaker on
later works without touching the board. A stored address is paged without an
inquiry, so the controller has no clock offset for it and page scans the peer's
whole window; a device that page scans every 2.56 s can need slightly more than
the HCI default of 5.12 s, which is why the page timeout is 10.24 s here. A
successful page still completes in the peer's first scan window.

If the speaker stays away for about a minute of failed attempts, the board stops
paging it and scans again; the bond is kept, so an inquiry prefers that speaker
once it returns, while any other audio renderer can be paired in the meantime.
That is how a new speaker replaces one that is gone. A scan that finds nothing
returns to paging the bond, because a headset only answers inquiries in pairing
mode: without that, one give-up would leave the board scanning for the rest of
the boot and never page the speaker again.

If a device turns out not to offer an A2DP sink, or refuses the stream for good,
it is skipped and the board looks for another one; it is not paged again until
the next reboot, though the bond stays intact. A speaker that is merely busy and
rejects one setup attempt is retried on the same link. Every inquiry result is
logged with its class of device, so a skipped speaker says why it was skipped.

The on-board LED shows the state: slow blink while idle, faster blink while
discovering or paging, solid once a speaker is connected, a double blink while
call audio is up, and a rapid blink if the controller failed to initialize.

The board is connectable but not discoverable (page scan only): it stays
reachable for a speaker that reconnects on its own, while no phone can find and
pair with a device that is not a sink. The stack reports inbound link requests
instead of accepting them, and the board accepts only the bonded speaker (or the
address it is paging); every other device is refused, so a stray peer cannot
occupy the link and look like the speaker. A pairing request is only accepted
from the peer the link chose.

The link-key store alternates between the two sectors (`src/bond.rs`): a save
erases and rewrites only the sector that does not hold the newest record, and
each record carries a sequence number and a CRC-32, so an interrupted write
falls back to the previous bond. The `BOND` region is reserved in `memory.x`, so
the linker can never place code there and reflashing with picotool leaves it
untouched. A key the speaker rejects is erased from flash after the failed
authentication, so a bond that went stale (the speaker forgot the pairing) does
not fail the same way on every boot: the next attempt pairs afresh.

## Handset mode (M1 bring-up)

The same ACL link carries two profiles: A2DP for music and HFP/HSP for calls.
The SDP database advertises both Audio Gateway records, and the voice service
registers the RFCOMM PSM once so a headset can open the Service Level
Connection. HFP is preferred; a headset without a Hands-Free record falls back
to HSP. Both profiles require an authenticated link, like A2DP. HFP currently
advertises narrowband CVSD only: wideband mSBC is implemented, but its
parameters stay on the legacy setup command until the HCI SCO audio route is
confirmed on the board. HSP is always narrowband CVSD.

The CYW43439 defaults synchronous audio to its PCM/I2S interface. The Pico W
wires only the SPI link, so the controller accepted both `Setup Synchronous
Connection` and `Enhanced Setup Synchronous Connection` with a success `Command
Status` and then never reported the link. `StackConfig::sco_over_hci` now sends
the Broadcom/Cypress/Infineon `Write_SCO_PCM_Int_Param` (`0xFC1C`, routing =
HCI) and `Write_Synchronous_Flow_Control_Enable` (`0x0C2F`) during
initialization. A `btmon` capture of a working Linux host with the same headset
confirmed that the HCI setup block itself was already correct. The remaining
step is verifying the route on hardware; [`DEBUG.md`](DEBUG.md) has the
measurements and the exact commands.

After the link is secure, the board waits two seconds and then prewarms the SLC,
so the first call does not pay for SDP and RFCOMM. Music keeps playing: the
voice session sits idle next to A2DP until a call starts.

M1 has no USB microphone and no mode gate, so the call is triggered by a
compile-time switch. Set `FORCE_CALL` to `true` in `src/call.rs` and flash: the
board answers as soon as the voice SLC is up, suspends A2DP, and (once the
synchronous link is up) sends a 1 kHz test tone to the headset while draining
the headset microphone. The log reports the profile, codec, SCO link, and a 60 s
statistics line; the LED double-blinks. A headset hangup ends the call and does
not immediately answer again. Leave the switch at `false` for normal music-only
operation.

The log says which synchronous link the controller is asked for. At boot,
`hci: controller voice features sco=… cvsd=… transparent=… esco=…` and
`hci: controller manufacturer=… lmp_version=…` report what the controller
advertises, and each call logs
`hfp: synchronous link setup codec=… enhanced=… packet_type=…`. With
`sco_over_hci`, a Broadcom/Cypress/Infineon controller also receives the two
SCO routing commands before `Ready`. If the
controller accepts `Enhanced Setup Synchronous Connection` but never reports the
link, the host only sees its own pending-setup deadline, which arrives as status
`0xfe` (`HOST_TIMEOUT`) and not as a controller error. The Audio Gateway then
retries once with the legacy `Setup Synchronous Connection` before failing the
call, so that case costs two setup attempts instead of one.

The USB microphone, the microphone-driven mode gate, and the automatic
suspend/resume hangover are the next milestone ([`PLAN_HFP.md`](PLAN_HFP.md)).

## How it fits together

```text
PC ──USB isochronous OUT──▶ UAC1 speaker ──1 ms PCM packets──▶ Chunk queue
                                                                   │  i16 samples
                                                                   ▼
                                                        PCM ring (static, i16)
                                                                   │  A2DP source facade
                                                                   ▼
  speaker ◀──SDP/AVDTP/RTP/SBC── CYW43439 ◀──HCI── bt-classic-embassy Runner
```

The runner calls its application hooks synchronously, so the USB capture task
and the A2DP pipeline cannot share the facade directly: the capture task queues
1 ms packets of interleaved `i16` through a bounded channel, and the pipeline
drains that queue into the facade's PCM ring from its service pass. The ring is
the buffer the media path encodes from.

Two deadlines keep the PCM flowing. The facade paces RTP packets from its own
timer, so the runner would otherwise visit the pipeline only when a packet is
due; a 4 ms drain deadline makes it move captured PCM into the ring as it
arrives, which is also what keeps the ring level meaningful for the rate
feedback.

### Sample-rate control

USB audio and Bluetooth are clocked independently: the host derives its frame
timing from its own crystal, while the A2DP packets are paced from the RP2350
timer. Without correction the PCM ring would slowly fill or empty and the audio
would glitch every few minutes.

The board therefore reports a rate feedback value to the host every 16 ms,
as UAC1 specifies for an asynchronous sink. The value is the buffered ring level
as a small correction around the nominal 48 kHz (about ±0.15 %), so the host
produces exactly what the Bluetooth link consumes. The ring integrates the
difference between the two clocks, so a proportional loop on its level settles
to zero steady-state error. While no stream feeds the ring the loop has no plant
to steer, so it reports the nominal rate and holds its level at the target
instead of driving the host to an extreme.

### Sample rate

Only 48 kHz stereo 16-bit is offered to the host, and the SBC preferences ask
for 48 kHz first. SBC, A2DP's mandatory codec, supports 48 kHz on every
compliant sink, so both sides normally agree and the resampler stays out of the
path. A sink that insists on 44.1 kHz still gets correct audio: the pipeline
runs the 48 kHz USB stream through a cubic interpolator (`src/resample.rs`)
before the PCM ring, so the pitch and duration stay right instead of playing too
slowly.

### Latency

The ring is steered to ten SBC frames (about 27 ms at 48 kHz) and an RTP packet
carries three SBC frames (about 8 ms), so the pipeline adds roughly 35 ms on top
of the USB packet and the 4 ms drain interval. `TARGET_FRAMES` in
`src/feedback.rs` and `frames_per_packet` in `src/pipeline.rs` are the two knobs:
a larger ring absorbs more jitter, a smaller one shortens the delay.

## Source layout

| File | Contents |
|------|----------|
| `src/main.rs` | Board wiring: peripheral init, USB device, CYW43 bring-up, task spawns, stack configuration |
| `src/app.rs` | `SourceApp`: the `Application` hooks, link, pipeline, and call routing |
| `src/link.rs` | Discovery, paging, security, and the bond |
| `src/target_policy.rs` | Which speaker to page, the reject list, and when to give up on a bond |
| `src/pipeline.rs` | The PCM ring, `A2dpSource` driving, and the media path |
| `src/call.rs` | The HFP/HSP Audio Gateway, SCO audio, and the speech rings |
| `src/voice.rs` | The voice SDP records and runtime configuration |
| `src/voice_profile.rs` | HFP-preferred, HSP-fallback discovery |
| `src/classify.rs` | Whether a failed stream setup is worth retrying on the peer |
| `src/resample.rs` | The 48 kHz USB stream resampled to the sink's rate |
| `src/usb_audio.rs` | The UAC1 speaker, PCM capture, and rate feedback |
| `src/feedback.rs` | The rate-feedback loop's arithmetic |
| `src/status.rs` | On-board LED indication |
| `src/status_pattern.rs` | The LED patterns |
| `src/bond.rs` | Link-key storage in the reserved flash sectors |
| `src/bond_record.rs` | The bond record encoding and CRC-32 |

## Build and flash

```sh
cargo build --release
```

With a debug probe and `probe-rs` installed, `cargo run --release` flashes and
streams the `defmt` logs over RTT. Without one, enter BOOTSEL mode and load the
ELF with picotool:

```sh
picotool load -u -v -x -t elf target/thumbv8m.main-none-eabihf/release/usb-to-bt-audio-pico2w
```

### Log level

`defmt` filters messages when the macros expand, so the level is chosen per
build, not at runtime. The default is `info`, and `DEFMT_LOG` stays overridable
from the shell (`.cargo/config.toml` sets `force = false`), so switching costs
only a rebuild:

```sh
DEFMT_LOG=debug cargo run --release
```

The levels are `off`, `error`, `warn`, `info`, `debug`, and `trace`. A bare level
is the default for every crate. A `crate=level` entry overrides one crate, and it
should sit next to a bare level: with only `crate=level` entries the other crates
fall back to `error`. Crate names use underscores, not the dashes of the package
name:

```sh
DEFMT_LOG=info,bt_classic_core=debug cargo run --release
DEFMT_LOG=info,usb_to_bt_audio_pico2w=debug cargo run --release
```

defmt makes Cargo track `DEFMT_LOG`, so a changed value rebuilds the affected
crates and no `cargo clean` is needed. A message the filter drops is not emitted,
and its argument expressions are not evaluated.

The dependency graph points at the sibling `bt-classic-rs` and `embassy`
checkouts, and patches `embassy-time`/`embassy-sync` to the local Embassy tree so
the whole graph shares one time driver and one set of channel types.

The modules that carry no hardware or logging dependency (`target_policy`,
`bond_record`, `classify`, `feedback`, `resample`, `status_pattern`, `voice`,
`voice_profile`) are covered by host tests in the `host-tests` package:

```sh
cd host-tests
cargo test
```

## Behaviour notes

- The CYW43439 pads every inquiry result record with one extra octet before the
  class of device, so the stack parses those records with
  `inquiry_result_extra_octet` set (`src/main.rs`). Without it a speaker's class
  of device is shifted left by a byte, nothing looks like an audio renderer, and
  the clock offset used to page a freshly discovered device is wrong.
- SBC only: A2DP's mandatory codec. AAC, aptX and LDAC are out of scope.
- AVRCP is not implemented. Audio does not need it, and as a source there is no
  target to be; media keys and absolute volume do not work, and the PC's volume
  slider scales the PCM in software, since the USB function exposes no volume
  control.
- One speaker at a time, and one stored bond. A bonded speaker that cannot be
  reached for about a minute stops being paged and the board scans again, which
  is how a different speaker can be paired without erasing anything; the old
  bond is replaced once the new speaker pairs, and a scan that finds nothing
  resumes paging the bond.
- The first run picks the first audio renderer it hears, so power on one speaker
  at a time. Pairing with this project's sibling
  [`bt-a2dp-sink-pico2w`](../bt-a2dp-sink-pico2w) works too: that board
  advertises itself as a loudspeaker.
- Storing a key erases a 4 KiB sector with interrupts disabled (tens of
  milliseconds), which happens once per pairing, while the link is idle.
- The host only streams while something plays: with no application open, the
  USB interface sits in its zero-bandwidth alternate setting and the board stops
  sending RTP packets. The AVDTP stream itself stays open today; suspending and
  resuming it is the first item in [`PLAN.md`](PLAN.md).
- Handset mode is advertised but not yet automatic: the USB side is a speaker
  only until M2 adds the microphone, and the HFP/HSP service is prewarmed but
  idle unless `FORCE_CALL` in `src/call.rs` is enabled. There is still one bond
  and one peer, so the music speaker and the call headset must be the same
  device for now.
- A call suspends A2DP rather than disconnecting it, and only a suspend the
  board asked for is resumed; a sink that suspends the stream on its own stays
  suspended.

## Roadmap

[`PLAN.md`](PLAN.md) lists the remaining music-path work with the files, tests,
and risks for each item: suspending the stream when playback stops, recovering
from a controller that never initializes, a bond-reset request, LED and
observability polish, a per-board USB serial number, and an optional polyphase
resampler.

Handset mode (HFP with HSP fallback) is tracked in
[`PLAN_HFP.md`](PLAN_HFP.md). M1, the voice spike, is in: both Audio Gateway
records, the HFP-preferred/HSP-fallback policy, SCO audio, and the forced-call
test tone. M2 adds the USB microphone and the mode gate that makes the switch
automatic.
