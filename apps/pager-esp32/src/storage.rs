//! Non-destructive microSD bring-up test using the LOLIN S3 HSPI wiring.

use crate::leds::StatusLeds;
use esp_idf_svc::hal::{
    gpio::{AnyIOPin, InputPin, OutputPin},
    sd::{spi::SdSpiHostDriver, SdCardConfiguration, SdCardDriver},
    spi::{Dma, SpiDriver, SpiDriverConfig, SPI3},
};
use esp_idf_svc::{fs::fatfs::Fatfs, io::vfs::MountedFatfs};
use pager_dahua::Config;
use std::{
    ffi::CString,
    fs::{self, File},
    io::{Read, Write},
    time::{SystemTime, UNIX_EPOCH},
};

const SD_SPI_KHZ: u32 = 4_000;
const TEST_CONTENT: &[u8] = b"dahua-pager-sd-self-test-v1\n";
const CONFIG_PATH: &str = "/sdcard/config.esp32.json";

type MountedSdFat = MountedFatfs<Fatfs<SdCardDriver<SdSpiHostDriver<'static, SpiDriver<'static>>>>>;

/// Keeps the SD-SPI host and FAT filesystem mounted for the firmware lifetime.
pub struct Storage {
    _mounted: MountedSdFat,
}

impl Storage {
    pub fn with_activity<T>(
        &self,
        leds: &mut StatusLeds<'_>,
        operation: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        with_storage_activity(leds, operation)
    }

    pub fn filesystem_capacity(&self) -> Result<(u64, u64), String> {
        let path = CString::new("/sdcard").expect("static mount path has no NUL bytes");
        let mut total_bytes = 0_u64;
        let mut free_bytes = 0_u64;
        let result = unsafe {
            esp_idf_svc::sys::esp_vfs_fat_info(path.as_ptr(), &mut total_bytes, &mut free_bytes)
        };
        if result != esp_idf_svc::sys::ESP_OK {
            return Err(format!("FAT capacity query failed with ESP error {result}"));
        }
        Ok((total_bytes, free_bytes))
    }

    pub fn load_config(&self, leds: &mut StatusLeds<'_>) -> Result<Config, String> {
        with_storage_activity(leds, || {
            log::info!("[CONFIG] loading full configuration from SD");
            let config = Config::load(CONFIG_PATH)
                .map_err(|_| "configuration is missing or invalid".to_owned())?;
            log::info!(
                "[CONFIG] loaded; cameras={} (NVR and Wi-Fi credentials hidden)",
                config.cameras.len()
            );
            Ok(config)
        })
    }

    pub fn save_config(&self, config: &Config, leds: &mut StatusLeds<'_>) -> Result<(), String> {
        with_storage_activity(leds, || {
            Config::save(CONFIG_PATH, config).map_err(|error| {
                format!(
                    "configuration save failed; previous file preserved or recoverable: {error}"
                )
            })?;
            log::info!("[CONFIG] saved full configuration to SD");
            Ok(())
        })
    }
}

pub fn run_sd_self_test(
    spi_peripheral: SPI3<'static>,
    sck: impl OutputPin + 'static,
    mosi: impl OutputPin + 'static,
    miso: impl InputPin + 'static,
    cs: impl OutputPin + 'static,
    leds: &mut StatusLeds<'_>,
) -> Result<Storage, String> {
    log::info!(
        "[STORAGE] initializing microSD over SPI3 at {} kHz; SCK=39 MISO=40 MOSI=41 CS=42",
        SD_SPI_KHZ
    );

    let spi = SpiDriver::new::<SPI3>(
        spi_peripheral,
        sck,
        mosi,
        Some(miso),
        &SpiDriverConfig::new().dma(Dma::Auto(4096)),
    )
    .map_err(|error| format!("SPI driver initialization failed: {error}"))?;

    let host = SdSpiHostDriver::new(
        spi,
        Some(cs),
        AnyIOPin::none(),
        AnyIOPin::none(),
        AnyIOPin::none(),
        None,
    )
    .map_err(|error| format!("SD-SPI host initialization failed: {error}"))?;

    let mut card_config = SdCardConfiguration::new();
    card_config.speed_khz = SD_SPI_KHZ;
    let card = SdCardDriver::new_spi(host, &card_config)
        .map_err(|error| format!("card initialization failed: {error}"))?;
    log::info!("[STORAGE] microSD card initialized; mounting FAT filesystem without formatting");

    let mut filesystem = Fatfs::new_sdcard(0, card)
        .map_err(|error| format!("FAT filesystem setup failed: {error}"))?;
    {
        filesystem.mount().map_err(|error| {
            format!("existing FAT volume could not be mounted (nothing formatted): {error}")
        })?;
    }
    log::info!("[STORAGE] existing FAT volume mount check passed");
    let _mounted = MountedFatfs::mount(filesystem, "/sdcard", 4)
        .map_err(|error| format!("FAT filesystem mount failed: {error}"))?;
    with_storage_activity(leds, || {
        let root_entries = fs::read_dir("/sdcard")
            .map_err(|error| format!("mounted FAT root is not accessible through VFS: {error}"))?;
        let mut entry_count = 0;
        for entry in root_entries {
            entry.map_err(|error| format!("FAT root directory read failed: {error}"))?;
            entry_count += 1;
        }
        log::info!("[STORAGE] FAT filesystem mounted at /sdcard; root entries={entry_count}");

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u32;
        let (path, mut file) = create_test_file(stamp)?;
        let test_result = (|| {
            file.write_all(TEST_CONTENT)
                .map_err(|error| format!("test file write failed: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("test file sync failed: {error}"))?;
            drop(file);
            log::info!("[STORAGE] test file written; bytes={}", TEST_CONTENT.len());

            let mut file =
                File::open(&path).map_err(|error| format!("test file reopen failed: {error}"))?;
            let mut content = Vec::new();
            file.read_to_end(&mut content)
                .map_err(|error| format!("test file read failed: {error}"))?;
            if content != TEST_CONTENT {
                return Err(format!(
                    "test file verification failed; expected={} bytes, read={} bytes",
                    TEST_CONTENT.len(),
                    content.len()
                ));
            }
            log::info!(
                "[STORAGE] test file read and verified; bytes={}",
                content.len()
            );
            Ok(())
        })();

        fs::remove_file(&path).map_err(|error| {
            format!("test completed with {test_result:?}, but file removal failed: {error}")
        })?;
        log::info!("[STORAGE] temporary test file removed");
        test_result
    })?;

    log::info!("[STORAGE] microSD read/write/delete self-test passed");
    log::info!("[STORAGE] card and FAT filesystem remain mounted for runtime");
    Ok(Storage { _mounted })
}

fn with_storage_activity<T>(
    leds: &mut StatusLeds<'_>,
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    leds.set_storage_activity(true)
        .map_err(|error| format!("green SD activity LED could not turn on: {error}"))?;
    let operation_result = operation();
    let led_off_result = leds
        .set_storage_activity(false)
        .map_err(|error| format!("green SD activity LED could not turn off: {error}"));

    match operation_result {
        Ok(value) => {
            led_off_result?;
            Ok(value)
        }
        Err(error) => {
            if let Err(led_error) = led_off_result {
                log::error!("[LED] failed to reset storage activity LED: {led_error}");
            }
            Err(error)
        }
    }
}

fn create_test_file(stamp: u32) -> Result<(String, File), String> {
    for attempt in 0..32_u32 {
        let path = format!(
            "/sdcard/PG{:06X}.TMP",
            stamp.wrapping_add(attempt) & 0x00FF_FFFF
        );
        match fs::symlink_metadata(&path) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("test file path check failed: {error}")),
        }
        let file =
            File::create(&path).map_err(|error| format!("test file create failed: {error}"))?;
        return Ok((path, file));
    }
    Err("could not find an unused temporary test filename".into())
}
