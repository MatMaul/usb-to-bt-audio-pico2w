//! A USB audio to Bluetooth Classic A2DP source for the Raspberry Pi Pico 2 W.
//!
//! The board enumerates as a USB speaker: the host streams 48 kHz stereo PCM to
//! it, and it forwards that audio to a Bluetooth speaker or headphones as an
//! A2DP source, encoding SBC with the `bt-classic-a2dp` sans-IO profile.
//!
//! The Bluetooth controller is the CYW43439 that the Pico 2 W shares with WiFi;
//! `cyw43` with the `bluetooth` feature exposes it as a `bt-hci-transport`
//! transport, which the `bt-classic-embassy` runner drives.
//!
//! Unlike a sink, a source has to find its own peer: the first time it runs an
//! inquiry and picks a nearby device that advertises audio rendering, and from
//! then on it pages the address stored with the bond. See [`link`].
//!
//! Module layout:
//!
//! - [`app`] — the [`bt_classic_embassy::Application`] the runner drives.
//! - [`bond`] — the persisted link key and speaker address.
//! - [`bond_record`] — the bond record encoding (host-testable).
//! - [`call`] — the HFP/HSP Audio Gateway, SCO audio, and the speech rings.
//! - [`classify`] — whether a failed stream setup is worth retrying on the peer.
//! - [`feedback`] — the USB rate-feedback loop's arithmetic (host-testable).
//! - [`link`] — discovery, connection state, security, and the bond.
//! - [`pipeline`] — AVDTP/SBC encoding and the media path.
//! - [`resample`] — the 48 kHz USB stream resampled to the sink's rate.
//! - [`status`] — the on-board LED.
//! - [`status_pattern`] — the LED patterns (host-testable).
//! - [`target_policy`] — which speaker to page and when to give up on it.
//! - [`usb_audio`] — the UAC1 speaker and the PCM capture queue.
//! - [`voice`] — the voice-profile SDP records and runtime configuration
//!   (host-testable).
//! - [`voice_profile`] — HFP-preferred, HSP-fallback discovery (host-testable).

#![no_std]
#![no_main]
#![deny(unsafe_code)]

mod app;
mod bond;
mod bond_record;
mod call;
mod classify;
mod feedback;
mod link;
mod pipeline;
mod resample;
mod status;
mod status_pattern;
mod target_policy;
mod usb_audio;
mod voice;
mod voice_profile;

use app::SourceApp;
use bond::BondStore;
use bt_classic_core::{
    AUTH_REQUIREMENT_BONDING, ClassOfDevice, DefaultStack, Duration as CoreDuration,
    EirAdvertisement, IoCapabilities, PairingAuthorization, PinCode, Role, ScanEnable, SdpConfig,
    SecurityConfig, SecurityManager, ServiceRecord, StackConfig, sdp_records,
};
use bt_classic_embassy::{DefaultBuffers, Runner};
use cyw43_pio::{PioSpi, RM2_CLOCK_DIVIDER};
use defmt::{info, unwrap, warn};
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_rp::executor::InterruptExecutor;
use embassy_rp::gpio::{Level, Output};
use embassy_rp::interrupt;
use embassy_rp::interrupt::{Interrupt, InterruptExt, Priority};
use embassy_rp::peripherals::{DMA_CH0, DMA_CH1, PIO0, USB};
use embassy_rp::pio::{InterruptHandler as PioInterruptHandler, Pio};
use embassy_rp::usb::InterruptHandler as UsbInterruptHandler;
use embassy_rp::{bind_interrupts, dma, usb};
use embassy_time::{Duration, Timer};
use embassy_usb::{Builder, Config};
use panic_probe as _;

bind_interrupts!(struct Irqs {
    PIO0_IRQ_0 => PioInterruptHandler<PIO0>;
    DMA_IRQ_0 => dma::InterruptHandler<DMA_CH0>, dma::InterruptHandler<DMA_CH1>;
    USBCTRL_IRQ => UsbInterruptHandler<USB>;
});

/// The name the source advertises.
const DEVICE_NAME: &str = "Pico 2 W A2DP Source";

/// Audio/Video major class, Portable Audio minor class, Rendering + Audio
/// service classes.
const PLAYER_CLASS_OF_DEVICE: ClassOfDevice = ClassOfDevice::new(0x24_04_1C);

/// The Audio Source and Audio Gateway service records a peer finds with SDP.
///
/// The two voice records live in [`voice`], next to the runtime configs whose
/// channels, feature mask, and version they must match.
static SDP_RECORDS: &[ServiceRecord] = sdp_records![
    bt_classic_a2dp::AUDIO_SOURCE_RECORD,
    voice::HFP_AG_RECORD[0],
    voice::HSP_AG_RECORD[0],
];

/// Page timeout in baseband slots (0.625 ms): 10.24 s.
///
/// A bonded speaker is paged without an inquiry, so the controller has no clock
/// offset for it and has to cover the peer's whole page-scan window. A device
/// that page scans every 2.56 s (repetition modes R1 and R2) can need slightly
/// more than the HCI default of `0x2000` (5.12 s), which is enough to make the
/// stored address time out even though the same page succeeds right after an
/// inquiry, when the clock offset is known. A successful page still answers in
/// the peer's first scan window, so the larger timeout only costs time when the
/// speaker is away.
const PAGE_TIMEOUT: u16 = 0x4000;

/// How long the stack waits for an outbound connection before cancelling it.
///
/// Must stay above [`PAGE_TIMEOUT`], or the stack gives up (and cancels) before
/// the controller's own page timeout expires.
const CONNECT_TIMEOUT: CoreDuration = CoreDuration::from_secs(15);

/// How long the watchdog may go unfed before the board resets.
///
/// A wedged executor, such as a stuck cyw43 runner, stops the feeding task and
/// the chip restarts instead of hanging silently.
const WATCHDOG_TIMEOUT: Duration = Duration::from_secs(5);

/// Feeds the hardware watchdog from a task, so a wedged executor resets.
#[embassy_executor::task]
async fn watchdog_task(mut watchdog: embassy_rp::watchdog::Watchdog<'static>) -> ! {
    loop {
        Timer::after(Duration::from_secs(1)).await;
        watchdog.feed(WATCHDOG_TIMEOUT);
    }
}

/// The executor the USB stack runs on.
///
/// The isochronous OUT endpoint holds a single packet: if the task that reads it
/// is not scheduled within a USB frame (1 ms), the packet is dropped silently,
/// the host's audio is lost, and the stream is choppy. SBC encoding shares the
/// thread-mode executor and blocks it for longer than a frame, so USB gets its
/// own executor above it.
static USB_EXECUTOR: InterruptExecutor = InterruptExecutor::new();

/// Polls [`USB_EXECUTOR`].
///
/// `on_interrupt` is unsafe because it may only run from the interrupt the
/// executor was started on. This handler is that interrupt, so the whole crate
/// still denies unsafe code: the allowance below is the single exception.
#[allow(unsafe_code)]
#[interrupt]
fn SWI_IRQ_0() {
    unsafe { USB_EXECUTOR.on_interrupt() }
}

/// Builds the USB device and runs it with its audio pipeline.
///
/// The device is built here rather than in `main` so that everything it owns
/// lives on [`USB_EXECUTOR`]: the driver and the device are not `Send`, so they
/// cannot be handed to a higher-priority executor from thread mode.
#[embassy_executor::task]
async fn usb_task(usb: embassy_rp::Peri<'static, USB>) {
    let usb_config = {
        let mut config = Config::new(0xc0de, 0xcafe);
        config.manufacturer = Some("Matthieu");
        config.product = Some(DEVICE_NAME);
        config.serial_number = Some("0001");
        // The CYW43 needs well above the 100 mA a bus-powered device may draw
        // on paper.
        config.max_power = 250;
        config.max_packet_size_0 = 64;
        config
    };

    let usb_driver = usb::Driver::new(usb, Irqs);
    static CONFIG_DESCRIPTOR: static_cell::StaticCell<[u8; 512]> = static_cell::StaticCell::new();
    static BOS_DESCRIPTOR: static_cell::StaticCell<[u8; 256]> = static_cell::StaticCell::new();
    static CONTROL_BUF: static_cell::StaticCell<[u8; 128]> = static_cell::StaticCell::new();
    let mut builder = Builder::new(
        usb_driver,
        usb_config,
        CONFIG_DESCRIPTOR.init([0; 512]),
        BOS_DESCRIPTOR.init([0; 256]),
        &mut [], // no msos descriptors
        CONTROL_BUF.init([0; 128]),
    );

    let audio = usb_audio::build(&mut builder);
    let device = builder.build();
    usb_audio::run(device, audio).await
}

/// The CYW43 driver, which also carries Bluetooth HCI traffic.
#[embassy_executor::task]
async fn cyw43_task(
    runner: cyw43::Runner<
        'static,
        cyw43::SpiBus<Output<'static>, PioSpi<'static, PIO0, 0>>,
        cyw43::Cyw43439,
    >,
) -> ! {
    runner.run().await
}

/// Advertises the source in extended inquiry responses.
///
/// SDP is still the authoritative discovery path, but the service UUIDs and the
/// class of device make the source recognizable in a scan list.
fn eir() -> EirAdvertisement {
    let mut eir = EirAdvertisement::new();
    // Audio Source and A2DP.
    let _ = eir.add_service_uuids16(true, &[0x110a, 0x110d]);
    let _ = eir.add_local_name(DEVICE_NAME);
    let _ = eir.add_class_of_device(PLAYER_CLASS_OF_DEVICE);
    eir
}

fn stack_config() -> StackConfig {
    StackConfig {
        local_name: DEVICE_NAME.try_into().unwrap_or_default(),
        class_of_device: PLAYER_CLASS_OF_DEVICE,
        eir: Some(eir()),
        // Page scan only: the board stays connectable for a speaker that
        // reconnects on its own, but no phone can find and pair with a device
        // that is not a sink.
        scan_enable: ScanEnable::Page,
        // Answer inbound links by hand: the stack reports
        // `Event::ConnectionRequest` and the link accepts it only when the peer
        // is the bonded speaker, so a phone or any other nearby device is
        // refused instead of occupying the link.
        auto_accept_connections: false,
        accept_role: Role::Peripheral,
        // The voice profiles accept inbound SCO/eSCO requests; the Audio
        // Gateway answers a call by setting it up itself, but a headset that
        // starts audio on its own is not refused either.
        accept_incoming_sco: true,
        // Just Works pairing with bonding: the peer confirms the pair and the
        // controller generates the link key. Pairing needs an application
        // decision, so the stack reports `Event::PairingRequest` and waits for
        // the application to accept or reject before answering the controller.
        security: SecurityConfig {
            io_capability: IoCapabilities::NoInputNoOutput,
            auto_reply_io_capability: false,
            pairing_authorization: PairingAuthorization::AppDecision,
            authentication_requirements: AUTH_REQUIREMENT_BONDING,
            ..SecurityConfig::default()
        },
        sdp: SdpConfig {
            server: Some(SDP_RECORDS),
            ..SdpConfig::default()
        },
        // Page a stored speaker long enough to reach a slow page-scan window,
        // and let the stack wait past the controller's own timeout.
        page_timeout: PAGE_TIMEOUT,
        connect_timeout: CONNECT_TIMEOUT,
        // Tear down a link whose peer vanished instead of keeping a phantom
        // connection that refuses every reconnect attempt.
        link_supervision_timeout: Some(0x2000),
        // Gate ACL output on the controller's advertised buffer count.
        //
        // The CYW43439 advertises eight ACL buffers but only has a 4 KiB host
        // ring in front of them. With flow control off the stack never gates, so
        // a media stream queues thousands of fragments, overruns the controller
        // ring, and once the controller stops draining it every later packet is
        // dropped: the link goes silent for good. With it on, at most eight
        // fragments are in flight (~2 KiB), and a link that cannot keep up shows
        // up as `WouldBlock` at the L2CAP layer instead of a dead transport.
        controller_to_host_flow_control: true,
        // The CYW43439 defaults synchronous audio to its PCM/I2S interface,
        // which is not wired on the Pico W. Route it over the HCI transport
        // instead. Without this the controller accepts a synchronous setup
        // command but never reports the resulting link. The stack only sends
        // the vendor command for Broadcom/Cypress/Infineon controllers, and
        // enables synchronous flow control reporting alongside it.
        sco_over_hci: true,
        ..StackConfig::default()
    }
}

#[embassy_executor::main(
    executor = "embassy_rp::executor::Executor",
    entry = "cortex_m_rt::entry"
)]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());

    // --- The CYW43439 shares one SPI link between its WiFi and Bluetooth
    // --- cores, and a host access that waits too long on that link can be
    // --- lost, leaving the controller's ring buffers desynchronized. Give the
    // --- bus its DMA completions at the highest priority and run the USB
    // --- device below them, so an isochronous packet cannot hold a transfer
    // --- up. `embassy_rp::init` leaves `DMA_IRQ_0` at the lowest priority.
    Interrupt::DMA_IRQ_0.set_priority(Priority::P0);
    Interrupt::USBCTRL_IRQ.set_priority(Priority::P3);

    // --- Start the watchdog before the controller bring-up so a hang during
    // --- the firmware load resets the board instead of wedging it.
    let mut watchdog = embassy_rp::watchdog::Watchdog::new(p.WATCHDOG);
    watchdog.start(WATCHDOG_TIMEOUT);
    spawner.spawn(unwrap!(watchdog_task(watchdog)));

    // --- USB audio: the host sees a plain 48 kHz stereo speaker.
    //
    // Runs on its own executor above this one, so a long SBC encode cannot delay
    // reading the isochronous endpoint. `USBCTRL_IRQ` stays below it: its handler
    // only wakes tasks, and the executor interrupt is what runs them.
    interrupt::SWI_IRQ_0.set_priority(Priority::P2);
    let usb_executor = USB_EXECUTOR.start(interrupt::SWI_IRQ_0);
    usb_executor.spawn(unwrap!(usb_task(p.USB)));

    // --- CYW43439: the WiFi firmware boots the chip, then the Bluetooth patch
    // --- firmware runs the BR/EDR controller on the same SPI link.
    let wifi_firmware = cyw43::aligned_bytes!("../../embassy/cyw43-firmware/43439A0.bin");
    let clm = cyw43::aligned_bytes!("../../embassy/cyw43-firmware/43439A0_clm.bin");
    let bluetooth_firmware = cyw43::aligned_bytes!("../../embassy/cyw43-firmware/43439A0_btfw.bin");
    let nvram = cyw43::aligned_bytes!("../../embassy/cyw43-firmware/nvram_rp2040.bin");

    let pwr = Output::new(p.PIN_23, Level::Low);
    let cs = Output::new(p.PIN_25, Level::High);
    // The CYW43 link takes PIO0 state machine 0 and DMA channels 0 and 1.
    let mut pio0 = Pio::new(p.PIO0, Irqs);
    let spi = PioSpi::new(
        &mut pio0.common,
        pio0.sm0,
        // The Pico 2 W module needs a slower bus than the divider default.
        RM2_CLOCK_DIVIDER,
        pio0.irq0,
        cs,
        p.PIN_24,
        p.PIN_29,
        dma::Channel::new(p.DMA_CH0, Irqs),
        dma::Channel::new(p.DMA_CH1, Irqs),
    );

    static CYW43_STATE: static_cell::StaticCell<cyw43::State> = static_cell::StaticCell::new();
    let state = CYW43_STATE.init(cyw43::State::new());
    let (_net, bluetooth, control, cyw43_runner) =
        cyw43::new_with_bluetooth(state, pwr, spi, wifi_firmware, bluetooth_firmware, nvram).await;
    // `pio0.common` stays alive in this task: dropping it would reset PIO0.
    spawner.spawn(unwrap!(cyw43_task(cyw43_runner)));
    spawner.spawn(unwrap!(status::task(control, clm)));

    // --- Bluetooth host stack and the A2DP source itself.
    //
    // Emergency bond reset: to forget the stored speaker without a full chip
    // erase, swap the `bonds` line below for this block, flash the board, and
    // let it boot once. It erases both bond sectors and then parks in `wfi`, so
    // nothing can pair over the erased sectors; the rest of `main` is
    // unreachable (expect `unreachable_code` and unused-variable warnings). Put
    // the `bonds` line back and flash again to run normally.
    //
    //     let mut bonds = BondStore::new(p.FLASH);
    //     match bonds.clear() {
    //         Ok(()) => info!("bond: erased; flash again without this block"),
    //         Err(error) => warn!("bond: erasing the bond failed: {}", error),
    //     }
    //     loop {
    //         cortex_m::asm::wfi();
    //     }
    let bonds = BondStore::new(p.FLASH);
    let security = SecurityManager::new(PinCode::DEFAULT);

    let mut runner = Runner::with_buffers(
        DefaultStack::new(stack_config()),
        bluetooth,
        SourceApp::new(security, bonds),
        // `DefaultBuffers` is derived from the stack's capacity constants and
        // leaves room for the packet type octet the CYW43439 hands over in one
        // piece.
        DefaultBuffers::new(),
    );
    if let Err(error) = runner.run().await {
        warn!(
            "bluetooth runner stopped: {:?}",
            defmt::Debug2Format(&error)
        );
    }
    info!("bluetooth runner finished");
    core::future::pending().await
}
