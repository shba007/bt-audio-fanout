use std::env;
use std::path::PathBuf;

fn main() {
    embuild::espidf::sysenv::output();
    println!("cargo:rerun-if-changed=src/bt_init.c");
    println!("cargo:rerun-if-changed=src/uart_init.c");

    // Compile our tiny C shim using the exact same ESP-IDF v5.3.2 headers & sdkconfig.h
    let idf_root = PathBuf::from("D:/build-tools/.embuild/esp-idf/v5.3.2");
    let sys_out = PathBuf::from(env::var("DEP_ESP_IDF_BIN_DIR").unwrap_or_default());

    let mut build = cc::Build::new();
    build.file("src/bt_init.c");
    build.file("src/uart_init.c");
    build.compiler("xtensa-esp32-elf-gcc");
    build.flag("-mlongcalls");
    build.flag("-ffunction-sections");
    build.flag("-fdata-sections");
    build.flag("-DESP_PLATFORM");

    // Include generated sdkconfig.h from esp-idf-sys OUT_DIR
    if let Ok(entries) =
        std::fs::read_dir("D:/build-tools/a/xtensa-esp32-espidf/release/build/esp-idf-sys")
    {
        for e in entries.flatten() {
            let cfg_dir = e.path().join("out/build/config");
            if cfg_dir.join("sdkconfig.h").exists() {
                build.include(cfg_dir);
                break;
            }
        }
    }
    let _ = sys_out;

    for rel in [
        "components/esp_common/include",
        "components/esp_system/include",
        "components/esp_hw_support/include",
        "components/esp_hw_support/port/esp32/include",
        "components/soc/include",
        "components/soc/esp32/include",
        "components/hal/include",
        "components/hal/esp32/include",
        "components/log/include",
        "components/freertos/FreeRTOS-Kernel/include",
        "components/freertos/FreeRTOS-Kernel/portable/xtensa/include",
        "components/freertos/FreeRTOS-Kernel/portable/xtensa/include/freertos",
        "components/freertos/config/include",
        "components/freertos/config/include/freertos",
        "components/freertos/config/xtensa/include",
        "components/freertos/config/xtensa/include/freertos",
        "components/freertos/esp_additions/include",
        "components/freertos/esp_additions/include/freertos",
        "components/esp_rom/include",
        "components/esp_rom/esp32/include",
        "components/esp_hw_support/port/esp32",
        "components/heap/include",
        "components/newlib/platform_include",
        "components/xtensa/include",
        "components/xtensa/esp32/include",
        "components/bt/include/esp32/include",
        "components/bt/host/bluedroid/api/include/api",
        "components/bt/common/api/include/api",
        "components/driver/uart/include",
        "components/esp_driver_uart/include",
        "components/esp_driver_gpio/include",
        "components/esp_hw_support/include",
    ] {
        build.include(idf_root.join(rel));
    }

    build.compile("bt_init");
}
