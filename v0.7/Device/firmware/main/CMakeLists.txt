idf_component_register(
    SRCS "main.c" "settings.c" "console.c" "eth.c" "capture.c" "encoder.c" "h264_ref_pool.c" "h264_sps.c" "link.c"
    INCLUDE_DIRS "."
    PRIV_REQUIRES
        amore_device tc358743
        esp_h264
        esp_driver_cam esp_driver_isp esp_driver_dma esp_driver_gpio esp_driver_i2c
        esp_driver_uart esp_driver_usb_serial_jtag esp_driver_tsens
        esp_app_format esp_eth esp_netif esp_event lwip
        esp_hw_support esp_psram esp_mm esp_timer nvs_flash
    LDFRAGMENTS "linker.lf")

# h264_ref_pool.c：圧縮の回路が使う内蔵 RAM を手放さず、作り直しても必ず確保できるようにする。
target_link_libraries(${COMPONENT_LIB} INTERFACE
    "-Wl,--wrap=esp_h264_aligned_malloc" "-Wl,--wrap=heap_caps_free")
# eth.c：再起動の前に Ethernet の回路を止める。
target_link_libraries(${COMPONENT_LIB} INTERFACE "-Wl,--wrap=esp_restart_noos")
