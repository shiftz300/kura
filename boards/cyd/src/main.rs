#![no_std]
#![no_main]
use embedded_hal::spi::SpiBus;
use embedded_hal_bus::spi::ExclusiveDevice;
use embedded_sdmmc::{Block, SdCard};
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    gpio::{Level, Output, OutputConfig},
    rom::crc::crc32_le,
    spi::master::{Config, Spi},
    time::{Instant, Rate},
};
use esp_println::println;
use kura_backend::{Access, Backend, Request};
use kura_sd::Sectors;
use static_cell::ConstStaticCell;
include!(concat!(env!("OUT_DIR"), "/pins.rs"));

esp_bootloader_esp_idf::esp_app_desc!();
static BLOCKS: ConstStaticCell<[Block; 32]> =
    ConstStaticCell::new([const { Block { contents: [0; 512] } }; 32]);
static BUFFER: ConstStaticCell<[u8; 16384]> = ConstStaticCell::new([0; 16384]);

static TIMES: ConstStaticCell<[u32; 4096]> = ConstStaticCell::new([0; 4096]);

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default();
    let config = config.with_cpu_clock(CpuClock::max());
    let p = esp_hal::init(config);
    let (sck, miso, mosi, cs) = sd_pins!(p);
    let cs = Output::new(cs, Level::High, OutputConfig::default());
    let mut bus = Spi::new(
        p.SPI3,
        Config::default().with_frequency(Rate::from_khz(400)),
    )
    .unwrap()
    .with_sck(sck)
    .with_miso(miso)
    .with_mosi(mosi);
    Delay::new().delay_millis(2);
    SpiBus::write(&mut bus, &[0xff; 10]).unwrap();
    SpiBus::flush(&mut bus).unwrap();
    let spi = ExclusiveDevice::new(bus, cs, Delay::new()).unwrap();
    let card = SdCard::new(spi, Delay::new());
    // Trigger card initialization at the low clock before switching to data mode.
    let size = card.num_bytes().unwrap();
    card.spi(|device| {
        device
            .bus_mut()
            .apply_config(&Config::default().with_frequency(Rate::from_mhz(20)))
    })
    .unwrap();
    let dev = Sectors::read_only(card, BLOCKS.take()).unwrap();
    let mut backend = Backend::open(
        dev,
        Request {
            access: Access::Read,
            max_transfer: 16384,
            latency_ns: None,
        },
        || Instant::now().duration_since_epoch().as_micros() * 1000,
    )
    .unwrap();
    let buf = BUFFER.take();
    let bytes = size.min(16 << 20) as usize / buf.len() * buf.len();
    if bytes < buf.len() {
        panic!("card too small for benchmark");
    }
    println!("card_bytes={} spi_hz=20000000", size);
    let timings = TIMES.take();
    let mut reference = None;
    for chunk in [4096usize, 16384, 16384, 4096] {
        let mut total = 0u64;
        let mut digest = 0u32;
        for (i, off) in (0..bytes).step_by(chunk).enumerate() {
            let start = Instant::now();
            backend
                .read_exact_at(off as u64, &mut buf[..chunk])
                .unwrap();
            let us = (Instant::now() - start).as_micros();
            total += us;
            timings[i] = us as u32;
            // Stream in logical byte order, so moving entire sectors changes the CRC.
            // The ROM checksum runs outside the timed interval.
            digest = crc32_le(digest, &buf[..chunk]);
        }
        if let Some(ref_digest) = reference {
            assert_eq!(digest, ref_digest);
        }
        reference = Some(digest);
        let samples = &mut timings[..bytes / chunk];
        samples.sort_unstable();
        println!(
            "RUST_SEQ bytes={} request={} io_us={} p99_us={} max_us={} selected={:?} crc32={:08x}",
            bytes,
            chunk,
            total,
            samples[(samples.len() * 99).div_ceil(100) - 1],
            samples[samples.len() - 1],
            backend.read_tuning().recommended(),
            digest
        );
    }
    println!("sweep=ok");
    idle()
}
fn idle() -> ! {
    loop {
        esp_hal::interrupt::wait_for_interrupt();
    }
}
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("storage probe failed: {}", info);
    idle()
}
