#!/usr/bin/env bash
# A local Mosquitto broker for the observer hardware tests: plaintext MQTT with a password on 1883,
# MQTT over TLS on 8883 with a self-signed test CA, anonymous clients refused, listening on the
# host's LAN address only.
#
#   broker.sh gen <dir> [--key ec256|ec384|rsa2048|rsa4096] [--host <addr>] [--user <name>]
#   broker.sh run <dir>        run the broker in the foreground (Ctrl-C stops it)
#   broker.sh start <dir>      run it in the background (pid in <dir>/mosquitto.pid)
#   broker.sh stop <dir>       stop a background broker
#   broker.sh sub <dir> [topic] subscribe (default 'meshcore/#'), one line per message on stdout
#   broker.sh dstart <dir>     run the broker in Docker instead (container embermesh-hil-broker)
#   broker.sh dstop <dir>      stop and remove the container
#   broker.sh dlogs <dir>      the container's broker log
#
# `gen` writes into <dir> (mode 700; refused inside a git work tree): the test CA (ca.key, ca.crt),
# a second CA the board must refuse (wrong-ca.crt), the server key and certificate signed by the
# CA for <addr> (IP and DNS SANs), a random MQTT password for <user> (default `observer`) in
# mqtt.pass (mode 600; never printed) with its hash in passwd, and mosquitto.conf. <addr> defaults
# to the source address of the default route. The key type sets the server certificate's key
# (default ec384, the heaviest ECDSA case; rsa4096 is the heaviest RSA case).
#
# The CA and the password are test material for this broker only. Nothing here touches the system
# Mosquitto service, its configuration, AppArmor or the firewall. On Ubuntu the packaged AppArmor
# profile of /usr/sbin/mosquitto lets it read only /etc/mosquitto: `run` and `start` then fail with
# "Unable to open config file". An administrator can allow <dir> in
# /etc/apparmor.d/local/mosquitto (for example `<dir>/** r,` and `<dir>/mosquitto.{log,pid} rw,`,
# then `sudo apparmor_parser -r /etc/apparmor.d/mosquitto`); this script does not do it.
#
# `dstart` avoids both AppArmor and a host firewall that blocks 1883/8883: it runs the
# eclipse-mosquitto:2 image (pinned by digest below) as the calling user, with <dir> mounted
# read-only and a container copy of the config (docker.conf: listeners on every container
# address, log to stdout), and publishes 1883 and 8883 on <addr> only. Docker-published ports
# usually bypass ufw's INPUT rules. Run as: bash --noprofile --norc broker.sh ...
set -euo pipefail
umask 077

die() {
    printf 'broker.sh: %s\n' "$*" >&2
    exit 1
}

usage() {
    sed -n '6,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//' >&2
    exit 2
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "$1 not found (install: sudo apt-get install -y $2)"
}

# The source address of the default route: the address other LAN hosts reach this host on.
lan_addr() {
    ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n 1
}

# Refuses a directory inside a git work tree: it holds keys and a password.
check_dir_outside_git() {
    local d="$1"
    if command -v git >/dev/null 2>&1 && git -C "$d" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        die "$d is inside a git work tree; use a scratch directory"
    fi
}

gen_key() {
    local kind="$1" out="$2"
    case "$kind" in
        ec256) openssl ecparam -name prime256v1 -genkey -noout -out "$out" ;;
        ec384) openssl ecparam -name secp384r1 -genkey -noout -out "$out" ;;
        rsa2048) openssl genrsa -out "$out" 2048 2>/dev/null ;;
        rsa4096) openssl genrsa -out "$out" 4096 2>/dev/null ;;
        *) die "unknown key type: $kind" ;;
    esac
}

cmd_gen() {
    local dir="" key="ec384" host="" user="observer"
    [ "$#" -ge 1 ] || usage
    dir="$1"
    shift
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --key) [ "$#" -ge 2 ] || usage; key="$2"; shift 2 ;;
            --host) [ "$#" -ge 2 ] || usage; host="$2"; shift 2 ;;
            --user) [ "$#" -ge 2 ] || usage; user="$2"; shift 2 ;;
            *) usage ;;
        esac
    done
    case "$dir" in -*) die "dir must not start with '-'" ;; esac
    [[ "$user" =~ ^[A-Za-z0-9_.-]{1,64}$ ]] || die "user must be 1-64 of [A-Za-z0-9_.-]"
    need openssl openssl
    need mosquitto_passwd mosquitto
    if [ -z "$host" ]; then
        host="$(lan_addr)"
        [ -n "$host" ] || die "no LAN address found; pass --host"
    fi
    [[ "$host" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || die "host must be an IPv4 address"

    mkdir -p -- "$dir"
    chmod 700 -- "$dir"
    check_dir_outside_git "$dir"
    dir="$(cd -- "$dir" && pwd)"

    # The test CA, and a second CA whose certificate the board must refuse.
    gen_key ec256 "$dir/ca.key"
    openssl req -x509 -new -key "$dir/ca.key" -sha256 -days 3650 \
        -subj "/CN=EmberMesh HIL test CA" -out "$dir/ca.crt"
    gen_key ec256 "$dir/wrong-ca.key"
    openssl req -x509 -new -key "$dir/wrong-ca.key" -sha256 -days 3650 \
        -subj "/CN=EmberMesh HIL wrong CA" -out "$dir/wrong-ca.crt"

    # The server certificate, for the LAN address and a DNS name.
    gen_key "$key" "$dir/server.key"
    cat >"$dir/server.ext" <<EOF
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=IP:$host,DNS:embermesh-hil-broker
EOF
    openssl req -new -key "$dir/server.key" -subj "/CN=$host" -out "$dir/server.csr"
    local digest=sha256
    case "$key" in ec384 | rsa4096) digest=sha384 ;; esac
    openssl x509 -req -in "$dir/server.csr" -CA "$dir/ca.crt" -CAkey "$dir/ca.key" \
        -CAcreateserial -days 825 "-$digest" -extfile "$dir/server.ext" -out "$dir/server.crt" \
        2>/dev/null
    rm -f -- "$dir/server.csr" "$dir/server.ext"

    # A random password: kept in a file, never printed. mosquitto_passwd takes it in its
    # arguments (visible to this user's processes for a moment): test material only.
    local pass
    pass="$(openssl rand -hex 16)"
    printf '%s\n' "$user" >"$dir/mqtt.user"
    printf '%s\n' "$pass" >"$dir/mqtt.pass"
    rm -f -- "$dir/passwd"
    mosquitto_passwd -c -b "$dir/passwd" "$user" "$pass"
    unset pass
    chmod 600 -- "$dir"/*

    cat >"$dir/mosquitto.conf" <<EOF
# Generated by broker.sh gen for the observer hardware tests. Test material only.
per_listener_settings false
allow_anonymous false
password_file $dir/passwd
persistence false
log_dest file $dir/mosquitto.log
log_type error
log_type warning
log_type notice
log_type information
connection_messages true
log_timestamp_format %Y-%m-%dT%H:%M:%S
pid_file $dir/mosquitto.pid

listener 1883 $host
protocol mqtt

listener 8883 $host
protocol mqtt
cafile $dir/ca.crt
certfile $dir/server.crt
keyfile $dir/server.key
tls_version tlsv1.2
EOF
    printf '%s\n' "$host" >"$dir/host"
    printf 'broker config in %s (host %s, user %s, server key %s)\n' "$dir" "$host" "$user" "$key"
}

conf_of() {
    local dir="$1"
    [ -f "$dir/mosquitto.conf" ] || die "no mosquitto.conf in $dir (run gen first)"
    printf '%s/mosquitto.conf\n' "$(cd -- "$dir" && pwd)"
}

# The broker image, pinned by its multi-arch index digest (eclipse-mosquitto:2 on 2026-11-30).
MOSQUITTO_IMAGE="eclipse-mosquitto@sha256:fa12172a051310efe5bcb7a6a11b77bd5faacb82cbacd7742aa758bf024fd8e4"
CONTAINER="embermesh-hil-broker"

# The container's config: the same broker, with the paths of the read-only mount.
write_docker_conf() {
    local dir="$1"
    cat >"$dir/docker.conf" <<EOF
# Generated by broker.sh dstart for the observer hardware tests. Test material only.
allow_anonymous false
password_file /hil/passwd
persistence false
log_dest stdout
log_type error
log_type warning
log_type notice
log_type information
connection_messages true
log_timestamp true
log_timestamp_format %Y-%m-%dT%H:%M:%S

listener 1883
protocol mqtt

listener 8883
protocol mqtt
cafile /hil/ca.crt
certfile /hil/server.crt
keyfile /hil/server.key
tls_version tlsv1.2
EOF
    chmod 600 -- "$dir/docker.conf"
}

cmd_dstart() {
    [ "$#" -eq 1 ] || usage
    need docker docker.io
    local dir host
    dir="$(cd -- "$1" && pwd)"
    [ -f "$dir/passwd" ] && [ -f "$dir/host" ] || die "$dir is not a broker.sh gen directory"
    host="$(cat -- "$dir/host")"
    write_docker_conf "$dir"
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    docker run -d --name "$CONTAINER" --user "$(id -u):$(id -g)" \
        -v "$dir:/hil:ro" -p "$host:1883:1883" -p "$host:8883:8883" \
        "$MOSQUITTO_IMAGE" mosquitto -c /hil/docker.conf >/dev/null
    sleep 1
    docker ps --filter "name=^${CONTAINER}\$" --format '{{.Status}}' | grep -q '^Up' ||
        die "the container did not stay up: $(docker logs "$CONTAINER" 2>&1 | tail -n 5)"
    printf 'broker container %s up on %s:1883 and :8883\n' "$CONTAINER" "$host"
}

cmd_dstop() {
    [ "$#" -eq 1 ] || usage
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
}

cmd_dlogs() {
    [ "$#" -eq 1 ] || usage
    docker logs "$CONTAINER" 2>&1
}

cmd_run() {
    [ "$#" -eq 1 ] || usage
    need mosquitto mosquitto
    exec mosquitto -c "$(conf_of "$1")"
}

cmd_start() {
    [ "$#" -eq 1 ] || usage
    need mosquitto mosquitto
    local conf
    conf="$(conf_of "$1")"
    if ! mosquitto -c "$conf" -d; then
        die "mosquitto did not start (AppArmor? see the header of this script)"
    fi
    printf 'broker started (log %s/mosquitto.log)\n' "$(dirname -- "$conf")"
}

cmd_stop() {
    [ "$#" -eq 1 ] || usage
    local pidfile pid
    pidfile="$(cd -- "$1" && pwd)/mosquitto.pid"
    [ -f "$pidfile" ] || die "no broker pid file in $1"
    pid="$(cat -- "$pidfile")"
    [[ "$pid" =~ ^[0-9]+$ ]] || die "bad pid file"
    kill "$pid" 2>/dev/null || true
    rm -f -- "$pidfile"
}

cmd_sub() {
    [ "$#" -ge 1 ] && [ "$#" -le 2 ] || usage
    need mosquitto_sub mosquitto-clients
    local dir host user
    dir="$(cd -- "$1" && pwd)"
    host="$(cat -- "$dir/host")"
    user="$(cat -- "$dir/mqtt.user")"
    # mosquitto_sub takes the password only as an argument: it comes from the file and is never
    # printed (test material, visible to this user's processes while the subscriber runs).
    exec mosquitto_sub -h "$host" -p 8883 --cafile "$dir/ca.crt" -u "$user" \
        -P "$(cat -- "$dir/mqtt.pass")" -v -t "${2:-meshcore/#}"
}

[ "$#" -ge 1 ] || usage
sub="$1"
shift
case "$sub" in
    gen) cmd_gen "$@" ;;
    run) cmd_run "$@" ;;
    start) cmd_start "$@" ;;
    stop) cmd_stop "$@" ;;
    sub) cmd_sub "$@" ;;
    dstart) cmd_dstart "$@" ;;
    dstop) cmd_dstop "$@" ;;
    dlogs) cmd_dlogs "$@" ;;
    *) usage ;;
esac
