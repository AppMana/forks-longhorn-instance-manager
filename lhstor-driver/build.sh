#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${1:-$HERE/out}"
WDK_CACHE="${LHSTOR_WDK_CACHE:-/tmp/lhstor-wdk-cache}"
WDK_VER="10.0.28000.3231"
KIT_VER="10.0.28000.0"

mkdir -p "$OUT_DIR" "$WDK_CACHE"

for pkg in "microsoft.windows.wdk.x64" "microsoft.windows.sdk.cpp"; do
  if [[ ! -d "$WDK_CACHE/$pkg/c/Include/$KIT_VER" ]]; then
    curl -fsSL -o "$WDK_CACHE/${pkg}.nupkg" "https://api.nuget.org/v3-flatcontainer/${pkg}/${WDK_VER}/${pkg}.${WDK_VER}.nupkg"
    mkdir -p "$WDK_CACHE/$pkg"
    7z x -y -o"$WDK_CACHE/$pkg" "$WDK_CACHE/${pkg}.nupkg" >/dev/null
    rm -f "$WDK_CACHE/${pkg}.nupkg"
  fi
done

WDK_INC="$WDK_CACHE/microsoft.windows.wdk.x64/c/Include/$KIT_VER"
SDK_INC="$WDK_CACHE/microsoft.windows.sdk.cpp/c/Include/$KIT_VER"
WDK_LIB="$WDK_CACHE/microsoft.windows.wdk.x64/c/Lib/$KIT_VER/km/x64"

CLANG_BIN="${CLANG_BIN:-$(command -v clang-18 || command -v clang)}"
LLD_LINK_BIN="${LLD_LINK_BIN:-$(command -v lld-link-18 || command -v lld-link)}"

"$CLANG_BIN" --target=x86_64-pc-windows-msvc \
  -O2 -Wall -Wextra -Werror \
  -fno-stack-protector -mno-stack-arg-probe -ffreestanding -fno-builtin \
  -Wno-pragma-pack -Wno-microsoft -Wno-unknown-pragmas -Wno-unused-function \
  -fms-extensions -fms-compatibility \
  -I"$HERE" \
  -isystem "$WDK_INC/km" \
  -isystem "$WDK_INC/km/crt" \
  -isystem "$SDK_INC/shared" \
  -isystem "$SDK_INC/km" \
  -isystem "$SDK_INC/ucrt" \
  -c "$HERE/lhstor.c" -o "$OUT_DIR/lhstor.obj"

"$LLD_LINK_BIN" /DRIVER /FIXED:NO /BASE:0x1C0000000 /ALIGN:0x1000 /FILEALIGN:0x1000 /TSAWARE:NO \
  /SUBSYSTEM:NATIVE,10.00 /OSVERSION:10.0 /ENTRY:DriverEntry \
  /NODEFAULTLIB /DYNAMICBASE /NXCOMPAT /HIGHENTROPYVA /RELEASE \
  /MERGE:.retplne=.rdata \
  /SECTION:.text,ERP /SECTION:.rdata,RP /SECTION:.data,RWP /SECTION:.pdata,RP \
  /OUT:"$OUT_DIR/lhstor.sys" "$OUT_DIR/lhstor.obj" \
  "$WDK_LIB/ntoskrnl.lib" "$WDK_LIB/storport.lib"

rm -f "$OUT_DIR/lhstor.obj"
cp "$HERE/lhstor.inf" "$OUT_DIR/lhstor.inf"
ls -lh "$OUT_DIR/lhstor.sys" "$OUT_DIR/lhstor.inf"
