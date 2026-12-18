# Tiny C shims (Bluedroid default config, UART0 audio reader). Built as an ESP-IDF component by
# esp-idf-sys, so they compile against the exact IDF headers and sdkconfig of the firmware.
idf_component_register(
    SRCS "bt_init.c" "uart_init.c"
    PRIV_REQUIRES bt driver
    WHOLE_ARCHIVE
)
