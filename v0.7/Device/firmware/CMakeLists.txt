# AMoRe v0.7 - HDMI 機器（ESP32-P4）のファームウェア。ESP-IDF v6.1 でビルドする。
#   idf.py build
cmake_minimum_required(VERSION 3.22)
include($ENV{IDF_PATH}/tools/cmake/project.cmake)
idf_build_set_property(MINIMAL_BUILD ON)
set(PROJECT_VER "0.7.0")
project(amore_device)
