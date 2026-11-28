# Shared by the nrf54-*.sh tools (sourced, never run). P7-DESIGN I10 contracts:
#   - every probe-rs command is pinned to one probe, never chosen interactively;
#   - nothing here writes UICR (0x00FFD000) or anything outside the windows each tool names;
#   - run the tools as: bash --noprofile --norc <tool> ...
# shellcheck shell=bash

readonly NRF54_CHIP="nRF54L15"
# Probe pin: VID:PID:serial in the probe-rs selector format. Default: the test board's CMSIS-DAP
# probe; override with the NRF54_PROBE environment variable. The value is validated strictly (4 hex,
# 4 hex, alphanumeric serial: no whitespace, no option-like or other characters) and must still
# match exactly one attached probe (check_probe).
nrf54_probe_valid() {
    local LC_ALL=C
    [[ "$1" =~ ^[0-9A-Fa-f]{4}:[0-9A-Fa-f]{4}:[0-9A-Za-z]+$ ]]
}
NRF54_PROBE="${NRF54_PROBE-2886:0066:69C403A1}"
if ! nrf54_probe_valid "$NRF54_PROBE"; then
    printf '%s: NRF54_PROBE must be VID:PID:SERIAL (hex:hex:alphanumeric)\n' "${0##*/}" >&2
    exit 1
fi
readonly NRF54_PROBE
# probe-rs prints the interface too ("2886:0066-1:69C403A1"); accept it.
_rest="${NRF54_PROBE#*:}"
NRF54_PROBE_RE="(^|[^0-9A-Za-z:])${NRF54_PROBE%%:*}:${_rest%%:*}(-[0-9]+)?:${_rest#*:}($|[^0-9A-Za-z:])"
unset _rest
readonly NRF54_PROBE_RE
# The only seam for tests: a stub probe-rs, honoured only with NRF54_TEST=1. Otherwise the
# installed binary is used whatever PROBE_RS says.
if [ "${NRF54_TEST:-}" = 1 ]; then
    PROBE_RS="${PROBE_RS:-probe-rs}"
else
    PROBE_RS=probe-rs
fi
readonly PROBE_RS
TOOLS_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
readonly TOOLS_DIR

die() {
    printf '%s: %s\n' "${0##*/}" "$*" >&2
    exit 1
}

py() { python3 -I "$@"; }

# Exactly one probe with the pinned serial must be attached (other probes may be).
check_probe() {
    local listing n
    listing="$("$PROBE_RS" list 2>&1)" || die "probe-rs list failed"
    n="$(printf '%s\n' "$listing" | grep -Ec "$NRF54_PROBE_RE" || true)"
    [ "$n" = 1 ] || die "expected exactly one probe $NRF54_PROBE, found $n"
}

# probe-rs <subcommand> [args...], always pinned to the chip and the probe.
probe() {
    local sub="$1"
    shift
    "$PROBE_RS" "$sub" --chip "$NRF54_CHIP" --probe "$NRF54_PROBE" --non-interactive "$@"
}

# dump_region <address> <words> <outfile>: read 32-bit words, write the image (mode 600), print
# its CRC32. Reads are only ever from the target.
dump_region() {
    local addr="$1" words="$2" out="$3"
    probe read --format simple-hex b32 "$addr" "$words" |
        py "$TOOLS_DIR/words2bin.py" --words "$words" --out "$out"
}
