cmake_minimum_required(VERSION 3.20)
project(nvdesk-engine LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

add_executable(wallpaper-engine WIN32
    engine/src/main.cpp
    engine/src/log.cpp
    engine/src/config.cpp
    engine/src/desktop_host.cpp
    engine/src/dcomp_tree.cpp
    engine/src/media_player.cpp
    engine/src/image_player.cpp
    engine/src/cloud_layer.cpp
    engine/src/particle_layer.cpp
    engine/src/power_policy.cpp
    engine/src/pipe_server.cpp
)

target_compile_definitions(wallpaper-engine PRIVATE
    UNICODE _UNICODE NOMINMAX WIN32_LEAN_AND_MEAN
)
target_include_directories(wallpaper-engine PRIVATE engine/src)

# Import table discipline (docs/adr/0001-architecture.md): system DLLs only.
target_link_libraries(wallpaper-engine PRIVATE
    d3d11 dxgi dcomp d2d1 dwrite
    mfplat mf mfuuid
    windowscodecs
    ole32 oleaut32
    shlwapi shell32 wtsapi32
    user32 gdi32 dwmapi
    psapi
)

# Static CRT (no VC++ redist), whole-program optimization, embedded manifest.
set_property(TARGET wallpaper-engine PROPERTY
    MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
set_property(TARGET wallpaper-engine PROPERTY INTERPROCEDURAL_OPTIMIZATION TRUE)

target_compile_options(wallpaper-engine PRIVATE /O2 /GL /Zc:inline /Gy /W3 /utf-8)
target_link_options(wallpaper-engine PRIVATE
    /LTCG /OPT:REF /OPT:ICF
    /MANIFEST:EMBED
    /MANIFESTINPUT:${CMAKE_CURRENT_SOURCE_DIR}/engine/engine.manifest
    /SUBSYSTEM:WINDOWS
)
