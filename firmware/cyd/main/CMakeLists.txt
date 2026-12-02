set(root "${CMAKE_CURRENT_LIST_DIR}/../../..")
if(CONFIG_KURA_BENCH_LOOPBACK)
    set(net_src "loopback.c" "${root}/ports/posix/range.c")
endif()
idf_component_register(SRCS ${net_src} "main.c" "card.c" "${root}/core/resource.c" "${root}/core/window.c" "${root}/core/writer.c" "${root}/ports/posix/file.c" "${root}/bench/storage.c"
    INCLUDE_DIRS "${root}/include" "${root}/ports/posix" "${root}/bench"
    PRIV_REQUIRES fatfs sdmmc esp_driver_gpio esp_driver_spi esp_driver_sdspi esp_timer esp_netif lwip)
