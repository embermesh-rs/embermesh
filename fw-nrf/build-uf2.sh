#!/usr/bin/env bash
# Builds the shipped firmware images and writes
#   fw-nrf/out/<bin>.{elf,bin,uf2}
# for rak3401_1w_{repeater,companion} (base 0x26000, S140 v6.1.1 layout),
# xiao_nrf52840_{repeater,companion,room_server,sensor,kiss} (base 0x27000, S140 v7 layout)
# heltec_t1_{repeater,companion,room_server,sensor,kiss} and lilygo_techo_{...same five} (base 0x26000,
# S140 v6.1.1 layout), and checks that each image
# starts at its base and ends below 0xD0000. `--bringup` also builds the dev-only bringup image
# (XIAO layout); `--p256-selftest` the dev-only on-target P-256 known-answer test (Heltec T1
# layout, feature p256-selftest; never shipped).
#
# Needs: the llvm-tools rustup component (for llvm-objcopy / llvm-readobj) and python3 for the
# vendored MeshCore uf2conv.py (vendor/meshcore/, see its UPSTREAM; override with
# UF2CONV=/path/to/uf2conv.py). Set SOURCE_DATE_EPOCH for a reproducible build date.
#
# nRF54L15 (P7): xiao_nrf54l15_{repeater,companion,room_server,sensor,kiss} link at RRAM 0 and
# end below the bond store at 0x14A000 (1320 KiB). They are flashed over SWD (tools/nrf54-flash.sh),
# so the output is fw-nrf/out/<bin>.{elf,hex} and no UF2. Each also gets a `-dev` variant
# (<bin>-dev.{elf,hex}) with the features `uart-companion,debug-awake` for HIL; never ship those.
# The size gates: the same role targets as the nRF52 (warn), 1320 KiB (fail),
# RAM free before the stack at least 16 KiB for the companion and 64 KiB for the others. Every
# nRF54 ELF must pass tools/elf-guard.py (nothing outside the app window, nothing in UICR), or the
# build fails; its hex is checked too. ONLY="bin1 bin2" limits both families. `--bringup-nrf54` and
# `--p256-selftest-nrf54` add the dev-only nRF54 bring-up and P-256 test images (name-dev.*).
#
# Size gates, on the flash an image occupies (its ELF load range): warn above
# the image's target (see `image_target_kib`: companion 560 KiB, repeater 450, room server and
# sensor 360, KISS 240; heltec_t1_companion, which carries the display and GPS code, 600), fail
# above 640 KiB. The report also prints the
# RAM the statics take and what is left between them and the fixed 24 KB main stack (the gates:
# companion >= 16 KB, repeater >= 64 KB free, after the stack high-water mark x 1.25, which the
# dev-stats log line and the bring-up image measure on hardware); a shortfall only warns here.
#
# Logs: release companion images compile out all log records (feature quiet-logs); the
# repeater, room server, sensor and KISS images keep INFO and drop DEBUG (feature info-logs). Dev (debug_assertions) builds keep everything. `VERBOSE=1 ./build-uf2.sh`
# builds release images with all logs and DEBUG level (feature verbose-logs; a plain debug build
# of a companion does not fit the slot).
#
# Host unit tests of the pure logic (run from the embermesh root, stable toolchain; fw-nrf/.cargo is
# the nightly thumb config): cargo test --manifest-path fw-nrf/host-tests/Cargo.toml \
#   --target x86_64-unknown-linux-gnu
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here"  # the pinned nightly (rust-toolchain.toml) applies from here
out="$here/out"
uf2conv="${UF2CONV:-$here/../vendor/meshcore/uf2conv.py}"
check_uf2="$here/../spikes/s1-ble/tools/check_uf2.py"
host="$(rustc -vV | sed -n 's/^host: //p')"
tools="$(rustc --print sysroot)/lib/rustlib/$host/bin"
objcopy="$tools/llvm-objcopy"
readobj="$tools/llvm-readobj"
nm="$tools/llvm-nm"
limit=$((0xD0000))
ram_start=$((0x20000008))
kb=1024
fail_bytes=$((640 * kb))
warned=0

# Warn targets that replace the role default, per image (KiB). The T1 companion links the display
# driver, UI and GPS task on top of the companion, so it gets 600 KiB (user decision 2026-11-25);
# an image not listed uses its role's target in `report`. The 640 KiB fail gate is the same for all.
declare -A image_target_kib=(
    [heltec_t1_companion]=600
    [lilygo_techo_companion]=600
)

for t in "$objcopy" "$readobj" "$nm"; do
    [ -x "$t" ] || { echo "missing $t (rustup component add llvm-tools)" >&2; exit 1; }
done
[ -f "$uf2conv" ] || { echo "missing $uf2conv (set UF2CONV)" >&2; exit 1; }
mkdir -p "$out"

# Lowest and highest load address of the ELF's file-backed PT_LOAD segments.
load_range() {
    local lo="" hi=0 pa="" fs
    while read -r key value; do
        case "$key" in
            PhysicalAddress:) pa=$((value)) ;;
            FileSize:)
                fs=$((value))
                if [ -n "$pa" ] && [ "$fs" -gt 0 ]; then
                    if [ -z "$lo" ] || [ "$pa" -lt "$lo" ]; then lo=$pa; fi
                    if [ $((pa + fs)) -gt "$hi" ]; then hi=$((pa + fs)); fi
                fi
                pa="" ;;
        esac
    done < <("$readobj" --program-headers "$1" | awk '/Type: PT_LOAD/{l=1} l&&/(PhysicalAddress|FileSize):/{print $1, $2} /FileSize:/{l=0}')
    echo "${lo:-0} $hi"
}

# Prints the size report of an image and applies the flash gates.
# Args: bin base role(companion|repeater|room_server|sensor|kiss|dev) flash_bytes
report() {
    local bin="$1" base="$2" role="$3" used="$4" elf="$5"
    local region=$((limit - base)) target=0 min_free=0 euninit stack_end
    case "$role" in
        companion) target=$((560 * kb)); min_free=$((16 * kb)) ;;
        repeater) target=$((450 * kb)); min_free=$((64 * kb)) ;;
        # Measured 2026-11-25: room 297 KiB, sensor 298 KiB, KISS 193 KiB. Targets leave ~17-25%
        # headroom; the hard 640 KiB fail gate still applies.
        room_server | sensor) target=$((360 * kb)); min_free=$((64 * kb)) ;;
        kiss) target=$((240 * kb)); min_free=$((64 * kb)) ;;
    esac
    if [ -n "${image_target_kib[$bin]:-}" ]; then target=$((image_target_kib[$bin] * kb)); fi
    printf '    flash: %d bytes (%d KiB) of %d (%d KiB free)' "$used" $((used / kb)) "$region" $(((region - used) / kb))
    if [ "$target" -gt 0 ]; then printf ', target %d KiB' $((target / kb)); fi
    printf '\n'
    if [ "$used" -gt "$fail_bytes" ]; then
        echo "    FAIL: image is larger than $((fail_bytes / kb)) KiB" >&2
        exit 1
    fi
    if [ "$target" -gt 0 ] && [ "$used" -gt "$target" ]; then
        echo "    WARN: image is over its $((target / kb)) KiB target" >&2
        warned=1
    fi
    euninit=$("$nm" "$elf" | awk '$3 == "__euninit" { print "0x" $1 }')
    stack_end=$("$nm" "$elf" | awk '$3 == "_stack_end" { print "0x" $1 }')
    if [ -n "$euninit" ] && [ -n "$stack_end" ]; then
        local statics=$((euninit - ram_start)) free=$((stack_end - euninit))
        printf '    RAM: statics %d bytes (%d KiB), free before the stack %d bytes (%d KiB)\n' \
            "$statics" $((statics / kb)) "$free" $((free / kb))
        if [ "$min_free" -gt 0 ] && [ "$free" -lt "$min_free" ]; then
            echo "    WARN: under $((min_free / kb)) KiB of free RAM" >&2
            warned=1
        fi
    fi
}

build() {
    local bin="$1" base="$2" role="${3:-dev}" extra="${4:-}" features=()
    # ONLY="bin1 bin2" builds just those images (a quick size check).
    if [ -n "${ONLY:-}" ] && [[ " $ONLY " != *" $bin "* ]]; then return 0; fi
    # Companions compile out the log records below WARN (they filter them at runtime anyway); the
    # other roles keep INFO for the USB console. Each bin is its own cargo invocation, so the
    # `log` features never unify across images.
    # VERBOSE=1 builds every image with full logs instead (feature verbose-logs, DEBUG level).
    # Every image names its features: --no-default-features, then the chip, the log features and
    # `qspi` for the boards with external flash (the XIAO and the T-Echo; the T1 and RAK3401 have
    # none, so their images link no QSPI driver; the build refuses a board with the flash and no
    # `qspi`). Companions drop the BLE stack crates' own log records (feature `stack-logs`, a
    # default feature): their Debug/format output is several KB and a companion's logs are not
    # routed anywhere readable.
    local flags=(--no-default-features)
    features=(nrf52840)
    case "$bin" in xiao_* | lilygo_* | bringup) features+=(qspi) ;; esac
    if [ -n "${VERBOSE:-}" ]; then
        features+=(verbose-logs stack-logs)
    elif [ "$role" = companion ]; then
        features+=(quiet-logs)
    elif [ "$role" = dev ]; then
        features+=(stack-logs)
    else
        # Repeater, room server, sensor and KISS: DEBUG and TRACE records are compiled out (they are
        # filtered at runtime already, so the INFO console is unchanged).
        features+=(stack-logs info-logs)
    fi
    if [ -n "$extra" ]; then features+=("$extra"); fi
    if [ "${#features[@]}" -gt 0 ]; then
        flags+=(--features "$(IFS=,; echo "${features[*]}")")
    fi
    local elf="$here/target/thumbv7em-none-eabihf/release/$bin"
    echo "==> $bin (base $base)"
    (cd "$here" && cargo build --release --bin "$bin" "${flags[@]}")

    read -r lo hi < <(load_range "$elf")
    if [ "$lo" -ne $((base)) ] || [ "$hi" -gt "$limit" ]; then
        printf 'ELF load range 0x%05x..0x%05x is outside %s..0xD0000\n' "$lo" "$hi" "$base" >&2
        exit 1
    fi
    printf '    ELF loads 0x%05x..0x%05x\n' "$lo" "$hi"
    report "$bin" $((base)) "$role" $((hi - lo)) "$elf"

    cp "$elf" "$out/$bin.elf"
    "$objcopy" -O binary "$elf" "$out/$bin.bin"
    # the vendored uf2conv.py runs in place, isolated (-I).
    python3 -I "$uf2conv" -c -f 0xADA52840 -b "$base" -o "$out/$bin.uf2" "$out/$bin.bin"
    python3 -I "$check_uf2" "$out/$bin.uf2" "$base"
}

# --- nRF54L15 -----------------------------------------------------------------------------------

target54=thumbv8m.main-none-eabihf
limit54=$((0x14A000))
ram_start54=$((0x20000000))
guard="$here/tools/elf-guard.py"
table54=()

# Builds one nRF54L15 image and writes out/<name>.{elf,hex}.
# Args: bin role(companion|repeater|room_server|sensor|kiss|dev) variant(release|dev) [extra features]
build54() {
    local bin="$1" role="$2" variant="$3" extra="${4:-}" name features=() flags=(--no-default-features)
    if [ -n "${ONLY:-}" ] && [[ " $ONLY " != *" $bin "* ]]; then return 0; fi
    # The nRF54 images take the nRF52 log policy: companions drop all records and the BLE stack
    # crates logs, the other roles keep INFO.
    features=(nrf54l15)
    if [ -n "${VERBOSE:-}" ]; then
        features+=(verbose-logs stack-logs)
    elif [ "$role" = companion ]; then
        features+=(quiet-logs)
    elif [ "$role" = dev ]; then
        features+=(stack-logs)
    else
        features+=(stack-logs info-logs)
    fi
    name="$bin"
    if [ "$variant" = dev ]; then
        name="$bin-dev"
        features+=(uart-companion debug-awake)
    fi
    if [ -n "$extra" ]; then features+=("$extra"); fi
    flags+=(--features "$(IFS=,; echo "${features[*]}")")
    local elf="$here/target/$target54/release/$bin"
    echo "==> $name (nRF54L15, RRAM 0)"
    (cd "$here" && cargo build --release --target "$target54" --bin "$bin" "${flags[@]}")

    # report() reads these (bash dynamic scope: the nRF52 values are untouched outside this function).
    local limit=$limit54 ram_start=$ram_start54 fail_bytes=$limit54
    read -r lo hi < <(load_range "$elf")
    if [ "$lo" -ne 0 ] || [ "$hi" -gt "$limit" ]; then
        printf 'ELF load range 0x%06x..0x%06x is outside 0..0x14A000\n' "$lo" "$hi" >&2
        exit 1
    fi
    printf '    ELF loads 0x%06x..0x%06x\n' "$lo" "$hi"
    report "$bin" 0 "$role" $((hi - lo)) "$elf"

    cp "$elf" "$out/$name.elf"
    "$objcopy" -O ihex "$elf" "$out/$name.hex"
    if ! python3 -I "$guard" "$out/$name.elf" || ! python3 -I "$guard" --hex "$out/$name.hex"; then
        echo "    FAIL: elf-guard refused $name (its files stay in $out for inspection; do not flash them)" >&2
        exit 1
    fi
    local euninit stack_end
    euninit=$("$nm" "$elf" | awk '$3 == "__euninit" { print "0x" $1 }')
    stack_end=$("$nm" "$elf" | awk '$3 == "_stack_end" { print "0x" $1 }')
    table54+=("$(printf '%-36s %8d %9d %12d  guard ok' "$name" $(((hi - lo) / kb)) $(((limit - (hi - lo)) / kb)) $(((stack_end - euninit) / kb)))")
}

build54_all() {
    local variant
    for variant in release dev; do
        build54 xiao_nrf54l15_companion   companion   $variant
        build54 xiao_nrf54l15_repeater    repeater    $variant
        build54 xiao_nrf54l15_room_server room_server $variant
        build54 xiao_nrf54l15_sensor      sensor      $variant
        build54 xiao_nrf54l15_kiss        kiss        $variant
    done
}

build xiao_nrf52840_repeater  0x27000 repeater
build xiao_nrf52840_companion 0x27000 companion
build heltec_t1_repeater      0x26000 repeater gps
build heltec_t1_companion     0x26000 companion display,gps
build rak3401_1w_repeater     0x26000 repeater
build rak3401_1w_companion    0x26000 companion
build xiao_nrf52840_room_server 0x27000 room_server
build xiao_nrf52840_sensor      0x27000 sensor
build xiao_nrf52840_kiss        0x27000 kiss
build heltec_t1_room_server   0x26000 room_server gps
build heltec_t1_sensor        0x26000 sensor gps
build heltec_t1_kiss          0x26000 kiss
build lilygo_techo_repeater   0x26000 repeater display,epd,gps
build lilygo_techo_companion  0x26000 companion display,epd,gps
build lilygo_techo_room_server 0x26000 room_server gps
build lilygo_techo_sensor     0x26000 sensor gps
build lilygo_techo_kiss       0x26000 kiss
want_bringup54="" want_p256_54=""
for arg in "$@"; do
    case "$arg" in
        --bringup) build bringup 0x27000 dev ;;
        --p256-selftest) build p256_selftest 0x26000 dev p256-selftest ;;
        --bringup-nrf54) want_bringup54=1 ;;
        --p256-selftest-nrf54) want_p256_54=1 ;;
        *) echo "unknown option $arg" >&2; exit 1 ;;
    esac
done
build54_all
if [ -n "$want_bringup54" ]; then build54 bringup_nrf54 dev dev; fi
if [ -n "$want_p256_54" ]; then build54 p256_selftest dev dev p256-selftest; fi
echo "UF2 files in $out"
if [ "${#table54[@]}" -gt 0 ]; then
    echo "nRF54L15 images in $out (.elf and .hex, flash with tools/nrf54-flash.sh):"
    printf '%-36s %8s %9s %12s\n' image KiB "free KiB" "RAM free KiB"
    printf '%s\n' "${table54[@]}"
fi
if [ "$warned" -ne 0 ]; then
    echo "size gates: warnings above" >&2
fi
