#include "esp_err.h"
#include "driver/uart.h"

esp_err_t uart0_audio_init(int baud_rate) {
    uart_config_t cfg = {
        .baud_rate = baud_rate,
        .data_bits = UART_DATA_8_BITS,
        .parity = UART_PARITY_DISABLE,
        .stop_bits = UART_STOP_BITS_1,
        .flow_ctrl = UART_HW_FLOWCTRL_DISABLE,
        .source_clk = UART_SCLK_DEFAULT,
    };
    esp_err_t err = uart_driver_install(UART_NUM_0, 16384, 0, 0, NULL, ESP_INTR_FLAG_IRAM);
    if (err != ESP_OK && err != ESP_ERR_INVALID_STATE) {
        return err;
    }
    err = uart_param_config(UART_NUM_0, &cfg);
    if (err != ESP_OK) {
        return err;
    }
    return ESP_OK;
}

int uart0_audio_read(uint8_t *buf, size_t max_len, uint32_t timeout_ms) {
    return uart_read_bytes(UART_NUM_0, buf, max_len, pdMS_TO_TICKS(timeout_ms));
}
