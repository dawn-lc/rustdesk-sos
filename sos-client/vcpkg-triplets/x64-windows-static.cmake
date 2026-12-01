# 只编 Release 的 x64-windows-static。
#
# 为什么需要它：vcpkg 自带的三元组不设 VCPKG_BUILD_TYPE，于是每个包**同时**编 Release 与
# Debug 两套（Debug 落在 installed/<triplet>/debug/lib）。本项目只链接 release 静态库，
# debug 那套从不用 —— 实测 FFmpeg 一家 release 9 分钟 + debug 11.5 分钟，libvpx 也各编一遍。
#
# 名字必须与内置三元组**完全一致**（x64-windows-static），因为 hwcodec / scrap 的 build.rs
# 把 installed/<arch>-windows-static 写死了；用 --overlay-triplets 指向本目录即可覆盖同名
# 三元组，安装目录仍然是 installed/x64-windows-static。
set(VCPKG_TARGET_ARCHITECTURE x64)
set(VCPKG_CRT_LINKAGE static)
set(VCPKG_LIBRARY_LINKAGE static)
set(VCPKG_BUILD_TYPE release)
