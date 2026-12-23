# Rust の静的ライブラリ（Device/crates/amore-device-ffi）を作ってリンクする。
#   rustup target add riscv32imafc-unknown-none-elf
idf_component_register(
    SRCS "port.c"
    INCLUDE_DIRS "include"
    PRIV_REQUIRES esp_hw_support esp_system heap log)

set(rust_target riscv32imafc-unknown-none-elf)
get_filename_component(workspace "${CMAKE_CURRENT_LIST_DIR}/../../.." ABSOLUTE)
set(cargo_dir "${CMAKE_CURRENT_BINARY_DIR}/cargo")
set(cargo_lib "${cargo_dir}/${rust_target}/release/libamore_device_ffi.a")
set(rust_lib "${CMAKE_CURRENT_BINARY_DIR}/libamore_device_rust.a")

if(NOT CMAKE_BUILD_EARLY_EXPANSION)
    # 変更の有無は cargo が判断する。
    add_custom_target(amore_rust
        COMMAND ${CMAKE_COMMAND} -E env "CARGO_TARGET_DIR=${cargo_dir}"
                cargo build --release --locked -p amore-device-ffi --target ${rust_target}
        COMMAND ${CMAKE_COMMAND} "-DAR=${CMAKE_AR}" "-DIN=${cargo_lib}" "-DOUT=${rust_lib}"
                -P "${CMAKE_CURRENT_LIST_DIR}/strip_builtins.cmake"
        WORKING_DIRECTORY "${workspace}"
        BYPRODUCTS "${rust_lib}"
        USES_TERMINAL
        VERBATIM)
    add_library(amore_rust_lib STATIC IMPORTED GLOBAL)
    set_target_properties(amore_rust_lib PROPERTIES IMPORTED_LOCATION "${rust_lib}")
    add_dependencies(amore_rust_lib amore_rust)
    add_dependencies(${COMPONENT_LIB} amore_rust)
    # Rust 側は port.c の関数を使い、port.c は Rust を使わないため、両方を1つのまとまりとしてリンクする。
    target_link_libraries(${COMPONENT_LIB} INTERFACE amore_rust_lib)
    target_link_libraries(amore_rust_lib INTERFACE ${COMPONENT_LIB})
endif()
