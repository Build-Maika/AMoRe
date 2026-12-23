# Rust の静的ライブラリから、C で書かれた補助関数（compiler-rt の popcountsi2 など）を除いた写しを作る。
#   cmake -DAR=… -DIN=… -DOUT=… -P strip_builtins.cmake
#
# Rust に同梱のこれらは soft-float ABI で作られていて、ESP-IDF（single-float ABI）と一緒にリンクできない。
# 同じ関数は ESP-IDF の libgcc にある。Rust から作られたもの（*.rcgu.o）はそのまま残す。
execute_process(COMMAND "${AR}" t "${IN}" OUTPUT_VARIABLE members COMMAND_ERROR_IS_FATAL ANY)
string(REGEX REPLACE "[\r\n]+" ";" members "${members}")
list(FILTER members INCLUDE REGEX "\\.o$")
list(FILTER members EXCLUDE REGEX "\\.rcgu\\.o$")
file(COPY_FILE "${IN}" "${OUT}.tmp")
if(members)
    execute_process(COMMAND "${AR}" d "${OUT}.tmp" ${members} COMMAND_ERROR_IS_FATAL ANY)
endif()
# 中身が同じなら更新しない（無駄なリンクを避ける）。
file(COPY_FILE "${OUT}.tmp" "${OUT}" ONLY_IF_DIFFERENT)
file(REMOVE "${OUT}.tmp")
