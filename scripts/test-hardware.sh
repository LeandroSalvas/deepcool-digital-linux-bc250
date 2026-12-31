#!/usr/bin/env bash
# Testes de hardware e de falha física para BC-250 + DeepCool CH270 (3633:0016).
# Uso:
#   ./scripts/test-hardware.sh check          (sem root: sensores, descoberta hwmon, permissões)
#   ./scripts/test-hardware.sh unplug-watch [segundos]   (desplugar/replugar cabo USB físico)
#   sudo ./scripts/test-hardware.sh usb-reset            (re-enumeration USB via authorized)
#   sudo ./scripts/test-hardware.sh reload-vrm           (recarrega bc250_vrm, muda hwmonN)
#   sudo ./scripts/test-hardware.sh sigterm-stall        (SIGTERM/systemctl stop durante falha USB)

set -euo pipefail

SERVICE="deepcool-ch270.service"
USB_VID="3633"
USB_PID="0016"
RESTORE_USB_SYSFS=""

cleanup() {
    if [[ -n "$RESTORE_USB_SYSFS" && -w "$RESTORE_USB_SYSFS/authorized" ]]; then
        echo 1 > "$RESTORE_USB_SYSFS/authorized" || true
        RESTORE_USB_SYSFS=""
    fi
}
trap cleanup EXIT INT TERM

need_root() {
    if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
        echo "erro: este subcomando precisa de root (use sudo $0 $*)" >&2
        exit 2
    fi
}

service_installed() {
    systemctl cat "$SERVICE" >/dev/null 2>&1
}

service_restarts() {
    systemctl show "$SERVICE" -p NRestarts --value 2>/dev/null || echo "0"
}

# Localiza diretório hwmon pelo nome do driver lendo hwmon*/name (nunca assume hwmonN).
find_hwmon_by_name() {
    local want="$1" d
    for d in /sys/class/hwmon/hwmon*; do
        [[ -r "$d/name" ]] || continue
        if [[ "$(cat "$d/name")" == "$want" ]]; then
            printf '%s\n' "$d"
            return 0
        fi
    done
    return 1
}

# Localiza o dispositivo USB (não interface) 3633:0016 em /sys/bus/usb/devices.
find_ch270_usb_sysfs() {
    local d
    for d in /sys/bus/usb/devices/*; do
        [[ -f "$d/idVendor" && -f "$d/idProduct" ]] || continue
        if [[ "$(cat "$d/idVendor")" == "$USB_VID" && "$(cat "$d/idProduct")" == "$USB_PID" ]]; then
            readlink -f "$d"
            return 0
        fi
    done
    return 1
}

# Localiza hidrawN do CH270 casando HID_ID do uevent em hexadecimal (bus=0003).
find_ch270_hidraw() {
    local d uevent id_line bus vid pid
    for d in /sys/class/hidraw/hidraw*; do
        [[ -e "$d" && -r "$d/device/uevent" ]] || continue
        uevent="$(cat "$d/device/uevent")"
        id_line="$(printf '%s\n' "$uevent" | sed -n 's/^HID_ID=//p' | head -n1)"
        [[ -n "$id_line" ]] || continue
        IFS=: read -r bus vid pid <<< "$id_line"
        bus="${bus:-}" vid="${vid:-}" pid="${pid:-}"
        if [[ "$bus" =~ ^[0-9A-Fa-f]+$ && "$vid" =~ ^[0-9A-Fa-f]+$ && "$pid" =~ ^[0-9A-Fa-f]+$ ]]; then
            # bus 0x0003 (USB), VID 0x3633, PID 0x0016.
            if (( 16#$bus == 3 && 16#$vid == 0x3633 && 16#$pid == 0x16 )); then
                printf '%s\n' "${d##*/}"
                return 0
            fi
        fi
    done
    return 1
}

read_first_line() {
    local f="$1"
    if [[ -r "$f" ]]; then
        head -n1 "$f"
    else
        printf 'N/A'
    fi
}

cmd_check() {
    echo "=== Kernel e plataforma ==="
    echo "kernel: $(uname -r)"

    echo
    echo "=== Mapa hwmon real (descoberto por name, sem hardcode) ==="
    local d name
    for d in /sys/class/hwmon/hwmon*; do
        [[ -r "$d/name" ]] || continue
        name="$(cat "$d/name")"
        printf '  %-10s -> %s\n' "${d##*/}" "$name"
    done

    echo
    echo "=== Sensores alvo da BC-250 ==="
    local k10 amd vrm fan f
    if k10="$(find_hwmon_by_name k10temp)"; then
        echo "k10temp: $k10 | $(read_first_line "$k10/temp1_label") = $(read_first_line "$k10/temp1_input") m°C"
    else
        echo "AVISO: k10temp não encontrado"
    fi
    if amd="$(find_hwmon_by_name amdgpu)"; then
        echo "amdgpu: $amd"
        echo "  edge=$(read_first_line "$amd/temp1_input") m°C | sclk=$(read_first_line "$amd/freq1_input") Hz | PPT avg=$(read_first_line "$amd/power1_average") uW"
        if [[ -e "$amd/device/gpu_busy_percent" ]]; then
            echo "  gpu_busy_percent=$(cat "$amd/device/gpu_busy_percent") % (device real: $(readlink -f "$amd/device"))"
        fi
    else
        echo "AVISO: amdgpu não encontrado"
    fi
    if vrm="$(find_hwmon_by_name bc250_vrm)"; then
        echo "bc250_vrm: $vrm"
        echo "  CPU VRM Temp=$(read_first_line "$vrm/temp1_input") m°C | GPU VRM Temp=$(read_first_line "$vrm/temp2_input") m°C"
        echo "  VIN=$(read_first_line "$vrm/in0_input") mV | GPU Power=$(read_first_line "$vrm/power2_input") uW"
    else
        echo "AVISO: bc250_vrm não encontrado (módulo carregado?)"
    fi
    if fan="$(find_hwmon_by_name nct6686)"; then
        echo "nct6686 ($fan):"
        for f in "$fan"/fan*_input; do
            [[ -e "$f" ]] || continue
            local idx label
            idx="${f##*/fan}"
            idx="${idx%_input}"
            label="$(read_first_line "$fan/fan${idx}_label")"
            printf '  fan%s (%s) = %s RPM\n' "$idx" "$label" "$(read_first_line "$f")"
        done
    fi

    echo
    echo "=== Clocks CPU (max policy cpuinfo_avg_freq) e GDDR6 unificada ==="
    local p khz max_khz=0
    for p in /sys/devices/system/cpu/cpufreq/policy*; do
        [[ -r "$p/cpuinfo_avg_freq" ]] || continue
        khz="$(cat "$p/cpuinfo_avg_freq")"
        if [[ "$khz" =~ ^[0-9]+$ ]] && (( khz > max_khz )); then
            max_khz="$khz"
        fi
    done
    echo "max cpuinfo_avg_freq: $((max_khz / 1000)) MHz (kHz bruto: $max_khz)"

    local mem_total=0 mem_avail=0 mk mv
    while read -r mk mv _; do
        case "$mk" in
            MemTotal:) mem_total="${mv:-0}" ;;
            MemAvailable:) mem_avail="${mv:-0}" ;;
        esac
    done < /proc/meminfo
    if (( mem_total > 0 && mem_avail <= mem_total )); then
        echo "GDDR6 pool unificado usado: $(( (mem_total - mem_avail) * 100 / mem_total ))% (MemTotal=$mem_total kB, MemAvailable=$mem_avail kB)"
    fi

    echo
    echo "=== CH270 USB / hidraw ==="
    if find_ch270_usb_sysfs >/dev/null; then
        echo "Dispositivo USB $USB_VID:$USB_PID presente em: $(find_ch270_usb_sysfs)"
    else
        echo "CH270 USB não está enumerado no barramento!"
    fi
    local hr
    if hr="$(find_ch270_hidraw)"; then
        echo "Nó hidraw do CH270: /dev/$hr"
        ls -l "/dev/$hr"
        if [[ -w "/dev/$hr" ]]; then
            echo "Permissão de escrita para o usuário atual ($(id -un)): OK"
        else
            echo "Permissão de escrita para o usuário atual ($(id -un)): NEGADA (instale a regra udev deploy/99-deepcool-ch270.rules)"
        fi
    else
        echo "Nenhum hidraw do CH270 encontrado (desconectado?)"
    fi

    echo
    echo "=== Serviço systemd ($SERVICE) ==="
    if service_installed; then
        echo "is-active: $(systemctl is-active "$SERVICE" || true) | NRestarts: $(service_restarts)"
        systemctl show "$SERVICE" -p MemoryCurrent -p TasksCurrent -p CPUUsageNSec -p ExecMainStatus --no-pager
        journalctl -u "$SERVICE" -n 8 --no-pager || true
    else
        echo "Serviço ainda não instalado (ver seção systemd no README.md)."
    fi
}

cmd_unplug_watch() {
    local duration="${1:-60}" end_ts now current prev="<init>" restarts0 restarts_now
    if service_installed; then
        restarts0="$(service_restarts)"
    else
        echo "erro: instale e inicie $SERVICE antes de rodar unplug-watch" >&2
        exit 2
    fi

    echo "Despluge o CH270 e repluge (pode ser em outra porta USB) durante os próximos ${duration}s..."
    end_ts=$(( $(date +%s) + duration ))
    prev="$(find_ch270_hidraw || printf '<ausente>')"
    echo "estado inicial: $prev"

    while :; do
        now="$(date +%s)"
        if (( now >= end_ts )); then
            break
        fi
        current="$(find_ch270_hidraw || printf '<ausente>')"
        if [[ "$current" != "$prev" ]]; then
            echo "[$(date +%H:%M:%S)] transição hidraw: $prev -> $current (is-active=$(systemctl is-active "$SERVICE" || true))"
            prev="$current"
        fi
        sleep 1
    done

    restarts_now="$(service_restarts)"
    sleep 3 # janela final para reconexão após último replug
    echo "estado final: $(find_ch270_hidraw || printf '<ausente>') | is-active=$(systemctl is-active "$SERVICE" || true) | NRestarts $restarts0 -> $restarts_now"
    journalctl -u "$SERVICE" -n 12 --no-pager || true

    if [[ "$(systemctl is-active "$SERVICE")" == "active" && "$restarts0" == "$restarts_now" ]]; then
        echo "PASS: serviço permaneceu ativo sem reinícios do systemd durante unplug/replug."
    else
        echo "FAIL: serviço reiniciou ou não está ativo." >&2
        exit 1
    fi
}

cmd_usb_reset() {
    need_root "$@"
    local usb_sysfs t0 deadline
    usb_sysfs="$(find_ch270_usb_sysfs || true)"
    if [[ -z "$usb_sysfs" ]]; then
        echo "erro: dispositivo USB $USB_VID:$USB_PID não encontrado" >&2
        exit 1
    fi

    RESTORE_USB_SYSFS="$usb_sysfs"
    t0="$(date +%s)"
    echo "Desautorizando USB em $usb_sysfs (simula desconexão/reset USB sem cabo)..."
    echo 0 > "$usb_sysfs/authorized"
    sleep 2
    echo 1 > "$usb_sysfs/authorized"
    RESTORE_USB_SYSFS=""

    echo "Aguardando daemon reconectar automaticamente..."
    deadline=$(( $(date +%s) + 30 ))
    while (( $(date +%s) < deadline )); do
        local logs
        logs="$(journalctl -u "$SERVICE" --since "@$t0" --no-pager 2>/dev/null || true)"
        if [[ "$logs" == *"conectado em"* ]]; then
            echo "PASS: daemon reconectou após USB reset/re-enumeration."
            printf '%s\n' "$logs"
            exit 0
        fi
        sleep 1
    done

    echo "FAIL: daemon não logou reconexão em 30s." >&2
    journalctl -u "$SERVICE" --since "@$t0" --no-pager || true
    exit 1
}

cmd_reload_vrm() {
    need_root "$@"
    local before after restarts0 restarts_now
    before="$(find_hwmon_by_name bc250_vrm || printf '<nenhum>')"
    restarts0="$(service_restarts)"

    echo "bc250_vrm antes: $before"
    echo "Descarregando módulo bc250_vrm..."
    modprobe -r bc250_vrm
    sleep 1
    echo "Recarregando módulo bc250_vrm..."
    modprobe bc250_vrm

    echo "Aguardando 12s (janela de detecção de falha + cooldown de re-descoberta)..."
    sleep 12

    after="$(find_hwmon_by_name bc250_vrm || printf '<nenhum>')"
    restarts_now="$(service_restarts)"
    echo "bc250_vrm depois: $after"
    echo "Serviço is-active=$(systemctl is-active "$SERVICE" || true) | NRestarts $restarts0 -> $restarts_now"
    journalctl -u "$SERVICE" --since "-25s" --no-pager || true

    if [[ "$after" != "<nenhum>" && "$(systemctl is-active "$SERVICE")" == "active" && "$restarts0" == "$restarts_now" ]]; then
        echo "PASS: driver recarregado ($before -> $after) e serviço saudável sem reiniciar."
    else
        echo "FAIL: verifique o driver bc250_vrm ou o estado do serviço acima." >&2
        exit 1
    fi
}

cmd_sigterm_stall() {
    need_root "$@"
    local usb_sysfs start_ms end_ms elapsed_ms status_code
    usb_sysfs="$(find_ch270_usb_sysfs || true)"
    if [[ -z "$usb_sysfs" ]]; then
        echo "erro: dispositivo USB $USB_VID:$USB_PID não encontrado" >&2
        exit 1
    fi

    if [[ "$(systemctl is-active "$SERVICE")" != "active" ]]; then
        systemctl start "$SERVICE"
        sleep 2
    fi

    echo "Provocando deautorização USB e enviando stop (SIGTERM) imediatamente..."
    RESTORE_USB_SYSFS="$usb_sysfs"
    echo 0 > "$usb_sysfs/authorized"
    start_ms="$(date +%s%3N)"
    systemctl stop "$SERVICE"
    end_ms="$(date +%s%3N)"
    elapsed_ms=$(( end_ms - start_ms ))

    echo 1 > "$usb_sysfs/authorized"
    RESTORE_USB_SYSFS=""

    status_code="$(systemctl show "$SERVICE" -p ExecMainStatus --value)"
    echo "Tempo de parada: ${elapsed_ms} ms | ExecMainStatus=$status_code (0 = saída limpa de main)"
    systemctl status "$SERVICE" --no-pager -l | head -n 15 || true

    if (( elapsed_ms < 8000 )) && [[ "$status_code" == "0" ]]; then
        echo "PASS: desligamento gracioso dentro do TimeoutStopSec=8s e com ExitCode 0."
    else
        echo "FAIL: parada lenta ou código de saída anormal." >&2
        exit 1
    fi
}

usage() {
    sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'
}

main() {
    local cmd="${1:-check}"
    shift || true
    case "$cmd" in
        check) cmd_check ;;
        unplug-watch) cmd_unplug_watch "$@" ;;
        usb-reset) cmd_usb_reset "$@" ;;
        reload-vrm) cmd_reload_vrm "$@" ;;
        sigterm-stall) cmd_sigterm_stall "$@" ;;
        -h|--help|help) usage ;;
        *)
            echo "subcomando desconhecido: $cmd" >&2
            usage >&2
            exit 2
            ;;
    esac
}

main "$@"
