# deepcool-digital-linux — Edição dedicada AMD BC-250 + DeepCool CH270

Fork especializado e reduzido de [Nortank12/deepcool-digital-linux](https://github.com/Nortank12/deepcool-digital-linux)
para **uma única plataforma e um único dispositivo**:

- **Plataforma:** AMD BC-250 (CachyOS, kernel `*-cachyos-bc250`, memória unificada GDDR6).
- **Dispositivo:** DeepCool **CH270 DIGITAL** (`USB HID 3633:0016`, `DC CH270-DIGITAL`, protocolo Gen 2 de 64 bytes).

> Todo o suporte genérico (outros 10 modelos DeepCool, GPUs NVIDIA/Intel, RAPL/MSRs, `hidapi`,
> `libloading`, `cpu-monitor`, `colored`) foi removido. As únicas dependências Rust são
> [`libc`](https://crates.io/crates/libc) e [`signal-hook`](https://crates.io/crates/signal-hook)
> (`default-features = false`, sem compilação de código C).

---

## Sumário
- [Mapeamento das páginas no painel](#mapeamento-das-páginas-no-painel)
- [Arquitetura e garantias](#arquitetura-e-garantias)
- [Build e testes](#build-e-testes)
- [Instalação (udev sem root + systemd)](#instalação-udev-sem-root--systemd)
- [Uso manual e opções de linha de comando](#uso-manual-e-opções-de-linha-de-comando)
- [Testes físicos de falha](#testes-físicos-de-falha)
- [Diagnóstico rápido](#diagnóstico-rápido)
- [Remoção / desinstalação](#remoção--desinstalação)

---

## Mapeamento das páginas no painel

### Modo padrão `auto` (cicla 3 páginas a cada 5 s)

O painel tem rótulos físicos fixos; cada página liga um modo `D6` do firmware CH270 e preenche
somente os campos visíveis daquela página (os demais ficam zerados para o *dirty-check*):

| Ordem | Página | Modo `D6` | `TEMP.` | `POWER` | `USAGE` | `FREQ.` / `FAN` |
|---|---|---|---|---|---|---|
| 1ª | CPU (`D6=2`) | `0x02` | `Tctl` (`k10temp` `temp1_input`) | PPT da APU (`amdgpu` `power1_average`, média em W) | Uso CPU % (`/proc/stat` delta `user+nice+system`+... vs `idle+iowait`) | Clock CPU MHz (`max` de `policy*/cpuinfo_avg_freq` ÷1000) |
| 2ª | GPU (`D6=4`) | `0x04` | `edge` (`amdgpu` `temp1_input`) | Potência do rail GPU (`bc250_vrm` `power2_input` "GPU Power", µW→W) | Uso GPU % (`gpu_busy_percent` via `device` canonicalizado) | `sclk` (`amdgpu` `freq1_input` Hz→MHz) |
| 3ª | VRM / GDDR6 / FAN (`D6=5`, layout físico `PSU`) | `0x05` | Maior temp VRM válida (`temp1` "CPU VRM Temp" / `temp2` "GPU VRM Temp") | Rail GPU em W (`power2_input`, `D28..D29`) | **Pool GDDR6 unificado %** (`D34`) | RPM do fan (`D37..D38`) |

`D35..D36` (segundo `POWER`, exclusivo de `D6=6`) fica sempre em zero no `D6=5`.

#### Por que GDDR6 usa `(MemTotal − MemAvailable) / MemTotal`?
A BC-250 tem memória **unificada**: a APU e a CPU compartilham o pool GDDR6. Os arquivos
`mem_info_vram_*` do `amdgpu` reportam apenas o *carveout* dedicado de 512 MiB, não o consumo real
do pool. Por isso a ocupação de GDDR6 é medida por `/proc/meminfo` (`MemTotal` e `MemAvailable`),
com proteção contra divisão por zero e *underflow* (`available > total`).

#### Seleção inteligente de fan (corrige RPM = 0 no `nct6686`)
Nesta BC-250, `fan1` (`CPU Fan`) frequentemente lê `0 RPM` (water cooler na bomba ou cabeçalho não usado),
enquanto `fan2` (`Pump Fan`) gira a ~1300 RPM. O daemon escolhe o fan na descoberta com a prioridade:
1. `--fan <LABEL>` (match exato *case-insensitive*, depois substring), se passado;
2. `CPU Fan` com `RPM > 0`;
3. `Pump Fan` com `RPM > 0`;
4. Qualquer fan com `RPM > 0` (maior RPM);
5. Fallback determinístico: `CPU Fan` → `Pump Fan` → menor índice existente.

Um RPM `0` lido com sucesso em um fan explicitamente escolhido (ou que realmente parou) é exibido
como `0` (valor real), enquanto falha de I/O/parse preserva o último valor válido.

### Modos fixos (`-m`)
- `auto` (padrão): cicla as 3 páginas acima.
- `cpu` / `cpu_freq`: fixa página CPU (`D6=2`).
- `cpu_fan`: fixa página CPU com FAN (`D6=3`), preenchendo RPM em `D17..D18` (corrige o bug do fork original que deixava RPM em zero).
- `gpu`: fixa página GPU (`D6=4`).
- `psu` / `vrm`: fixa página VRM + GDDR6% + FAN (`D6=5`).

---

## Arquitetura e garantias

### Sensores (`src/sensors/`)
- **Descoberta dinâmica de `hwmon`:** varre `/sys/class/hwmon/hwmon*/name` e `<canal>_label`.
  Nunca fixa `hwmon3`/`hwmon5` nem `card0`/`card1`. Ignora `hidpp_battery_*` e `nvme`.
  GPU `busy` resolve o symlink `hwmonN/device` via `canonicalize` até `gpu_busy_percent` do PCI real.
  Em falhas consecutivas (≥5) com *cooldown* de 5 s, re-descobre e reabre todos os FDs (suporta
  recarga do módulo `bc250_vrm` que muda `hwmonN` em runtime).
- **Leituras sem alocação e sem `open` por ciclo:** todos os arquivos rápidos são pré-abertos na
  descoberta e lidos via `pread` (`FileExt::read_at` offset 0) para buffers `[u8]` na stack.
  Parsers puros com `checked_add`/`checked_mul`/`checked_sub` (zero *underflow*, zero divisão por zero).
- **Zero alocação de heap no loop principal:** sem `String`/`Vec`/`format!` por ciclo; alocações
  ocorrem apenas no startup ou em re-descoberta rara de falha.
- **Fallback seguro (último valor válido ou 0):** o painel de 7 segmentos não mostra `--`.
  Leituras inválidas ou fora de faixa (`temp` em `-20..=125 °C`, `gpu_busy` ≤100, potência ≤500 W,
  fan ≤20.000 RPM) preservam o último valor válido (`Metrics` inicializado em zero).
- **Worker separado para `bc250_vrm` (`src/sensors/vrm.rs`):** cada leitura faz transação SMBus
  real de 15–35 ms (picos de 72 ms), o que atrasaria o painel no loop principal — e `bc250d` e
  `cyan-skillfish-governor-smu` já usam o mesmo barramento. O worker lê a cada 2 s em thread própria
  e publica em atômicos (`AtomicI32`). Anti-wedge do bug `797` do controlador Nuvoton:
  - Cross-check de `in0_input` (`VIN`) em `9,0..=14,0 V` quando presente — se o SMBus travar
    devolvendo palavra *stale* `797`, o lote inteiro é rejeitado.
  - Temperaturas aceitas só em `1..=150 °C`; potência do rail em `0..=250 W`.
  - Valores inválidos nunca sobrescrevem os atômicos (último valor válido preservado).
  - Após 3 lotes inválidos seguidos, fecha os FDs (`Drop` via RAII) e re-descobre o `hwmonN`.

### USB (`src/usb.rs`)
- **Descoberta por `uevent` + validação de `rdev`:** procura `/sys/class/hidraw/hidraw*/device/uevent`
  com `HID_ID=0003:...3633:...0016` (hex tolerante a zeros à esquerda) e confirma que `rdev`
  (major:minor) de `/dev/hidrawN` bate com `<sysfs>/dev` — evita escrever em outro dispositivo
  quando o kernel reaproveita o número `hidrawN` após replug rápido.
- **Thread escritora dedicada (nunca no loop principal):** `write()` em hidraw chama
  `usbhid_output_report` → `usb_interrupt_msg(..., timeout=5000ms)` no kernel, que pode
  bloquear até 5 s. Essa thread abre o nó com `O_WRONLY | O_NONBLOCK | O_CLOEXEC` e fecha
  via RAII (`File`) em toda falha (zero vazamento de FDs).
- **Detecção imediata de unplug ocioso, sem *busy-wait*:** `poll` no fd hidraw com `events = 0`
  bloqueia no kernel (o kernel mascara `EPOLLOUT` em `do_pollfd`) e acorda instantaneamente em
  `POLLERR | POLLHUP | POLLNVAL` (unplug, reset USB ou `HIDIOCREVOKE`).
- **Backoff exponencial com teto:** `1s → 2s → 4s → 8s → 16s → 30s` (teto 30 s). Conexão estável
  por ≥30 s restaura o passo para `1s`. Espera em fatias de ≤50 ms (`poll` de timeout) checando `stop`.
- **Dirty-check + keepalive:** compara os 64 bytes contra o último pacote gravado com `Ok(64)`;
  reenvia apenas quando muda algo visível na página, ao trocar de página, ao (re)conectar, ou a cada
  *keepalive* (padrão 5 s; `--keepalive 0` = envio estrito por mudança).
- **Logs sem flood:** só em transições de estado/categoria (conectou, desconectou, não encontrado,
  erro de permissão com dica da regra udev, erro de I/O).

### Sinais e desligamento (`src/signals.rs`, `src/main.rs`)
- `SIGINT`/`SIGTERM` registrados com `signal-hook` na ordem correta: primeiro `flag` (`AtomicBool`),
  depois self-pipe (`pipe2(O_NONBLOCK | O_CLOEXEC)`). O loop principal dorme em `libc::poll` no pipe.
- No sinal: drena o pipe, verifica a flag e **retorna `ExitCode::SUCCESS` de `main`** (sem `process::exit`
  no loop, sem `panic`, sem `join` em thread potencialmente presa em transação USB de 5 s).
  `Drop` de `SignalGuard` desregistra os handlers (`low_level::unregister`) e fecha os FDs do pipe.
- `Cargo.toml` (`release`): `opt-level = "z"`, `lto = true`, `codegen-units = 1`, `panic = "abort"`,
  `strip = true` (~380 KB). Em não-teste vale `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`.
- `device-list/tables/ch-series-gen2.md` é mantido apenas como referência da tabela oficial de
  offsets `D0..D41` usada por `src/protocol.rs`.

---

## Build e testes

No CachyOS / Arch Linux, basta o pacote `rust` (já inclui `cargo`, `rustc`, `clippy` e `rustfmt`):

```bash
sudo pacman -S --needed rust
```

Validação estática e testes unitários:

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

Build de release otimizado para tamanho (`panic = "abort"`, LTO, strip):

```bash
cargo build --release
ls -lh target/release/deepcool-digital-linux
```

---

## Instalação (udev sem root + systemd)

Os arquivos prontos estão em `deploy/`:
- `deploy/99-deepcool-ch270.rules`
- `deploy/deepcool-ch270.service`

### Passo a passo completo (copiar e colar)

```bash
# 1. Build release (se ainda não feito)
cargo build --release

# 2. Instala o binário em /usr/local/bin
sudo install -Dm755 target/release/deepcool-digital-linux /usr/local/bin/deepcool-digital-linux

# 3. Cria grupo e usuário de sistema sem privilégios "deepcool" (idempotente)
sudo groupadd -f -r deepcool
id -u deepcool >/dev/null 2>&1 || sudo useradd -r -g deepcool -M -s /usr/bin/nologin -c "DeepCool CH270 daemon" deepcool

# 4. Regra udev restrita ao CH270 (3633:0016), MODE 0660 + grupo deepcool + uaccess
sudo install -Dm644 deploy/99-deepcool-ch270.rules /etc/udev/rules.d/99-deepcool-ch270.rules
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=hidraw

# 5. Confere as permissões aplicadas (esperado: crw-rw---- 1 root deepcool)
ls -l /dev/hidraw*

# 6. Instala e inicia o serviço systemd
sudo install -Dm644 deploy/deepcool-ch270.service /etc/systemd/system/deepcool-ch270.service
sudo systemctl daemon-reload
sudo systemctl enable --now deepcool-ch270.service

# 7. Status e logs ao vivo
systemctl status deepcool-ch270.service
journalctl -u deepcool-ch270.service -f
```

> **Acesso para o seu usuário de desktop (opcional):** a regra já inclui `TAG+="uaccess"`, que concede
> ACL ao usuário logado localmente no seat. Se preferir acesso por grupo em qualquer shell:
> `sudo usermod -aG deepcool "$USER"` e faça logout/login.
>
> **Reinicie `bc250d` se ele também escrever no CH270:** apenas um processo deve enviar pacotes de
> telemetria ao painel por vez. Se você usa `bc250-control-center`/`bc250d` para outras funções,
> desative o driver de display dele para o CH270 (dois escritores alternando `D6` causam piscar/troca de tela).

<details>
<summary><b>Conteúdo da regra udev (<code>/etc/udev/rules.d/99-deepcool-ch270.rules</code>)</b></summary>

```udev
# DeepCool CH270 DIGITAL (USB HID VID 3633, PID 0016) — acesso sem root via grupo deepcool.
# Sem filtro ACTION: aplica tanto em "add" quanto em "udevadm trigger" (change) sem exigir replug.
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="3633", ATTRS{idProduct}=="0016", GROUP="deepcool", MODE="0660", TAG+="uaccess"
```
- Restrita exclusivamente ao CH270 (`3633:0016`) — não abre permissão em outros dispositivos HID.
- Sem filtro `ACTION==` para que `udevadm trigger` (ação `change`) aplique imediatamente sem replug.
- `MODE="0660"` em vez de `0666` (não expõe escrita HID para qualquer usuário do sistema).
</details>

<details>
<summary><b>Conteúdo do serviço systemd (<code>/etc/systemd/system/deepcool-ch270.service</code>)</b></summary>

```ini
[Unit]
Description=DeepCool CH270 digital display daemon (AMD BC-250)
After=local-fs.target

[Service]
Type=simple
User=deepcool
Group=deepcool
ExecStart=/usr/local/bin/deepcool-digital-linux -m auto -u 1000 --page-interval 5 --keepalive 5
Restart=always
RestartSec=3s
TimeoutStopSec=8s
KillSignal=SIGTERM
FinalKillSignal=SIGKILL

# Limites de recursos.
# CPUWeight=10 (e nao CPUQuota baixo) preserva fatias contiguas para transacoes SMBus/I2C.
CPUWeight=10
MemoryMax=32M
TasksMax=16
LimitNOFILE=128

# Hardening compativel com leitura de sysfs/procfs e escrita exclusiva em /dev/hidrawN.
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=no
DevicePolicy=closed
DeviceAllow=char-hidraw rw
ProtectKernelModules=yes
ProtectKernelTunables=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
RestrictAddressFamilies=none
RestrictNamespaces=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
CapabilityBoundingSet=
AmbientCapabilities=
RestrictRealtime=yes
RestrictSUIDSGID=yes
UMask=0077

[Install]
WantedBy=multi-user.target
```

**Por que esses limites:**
- `CPUWeight=10` e **não** `CPUQuota=2%`: quotas rígidas muito baixas no cgroup v2 fatiam o tempo de CPU
  em janelas de 100 ms e podem interromper transações no meio do ciclo. `CPUWeight=10` apenas cede
  prioridade a processos pesados quando há disputa de CPU, sem fatiamento artificial.
- `MemoryMax=32M`: o RSS medido em execução real é ~2,8 MB; 32 MB dá folga de >10× e impede crescimento anormal.
- `TasksMax=16`: o processo usa exatamente **3 threads** (`main`, `bc250-vrm`, `ch270-usb`).
- `LimitNOFILE=128`: uso real é **34 FDs** (16 policies cpufreq + sensores pré-abertos + 3 stdio + 3 do self-pipe), bem abaixo de 128.
- `After=local-fs.target` (e **não** `After=multi-user.target`): evita ciclo de ordenação com
  `WantedBy=multi-user.target`. Como a reconexão USB é automática em background, não há necessidade
  de esperar a enumeração USB terminar — o daemon pode subir cedo e acha o CH270 quando ele aparecer.
- `PrivateDevices=no` + `DevicePolicy=closed` + `DeviceAllow=char-hidraw rw`: mantém `/dev` visível e
  configura filtro eBPF no cgroup v2 permitindo *character devices* do grupo `hidraw` (`/proc/devices`)
  — incluindo números major/minor futuros em replugs — além dos pseudo-dispositivos padrão (`/dev/null` etc.).
- `DeviceAllow` não é filtrado por `hidrawN`: protege contra replug em outro nó sem exigir reinício do serviço.
- `ProtectKernelTunables=yes` e `ProtectSystem=strict`: o daemon só **lê** `/sys` e `/proc` (`pread`), nunca escreve.
</details>

---

## Uso manual e opções de linha de comando

Depois de aplicada a regra udev (ou usando `sudo`):

```bash
# Modo auto padrão (cicla CPU -> GPU -> VRM/GDDR6/FAN a cada 5s)
/usr/local/bin/deepcool-digital-linux

# Fixar página GPU e atualizar sensores a cada 500ms, sem keepalive
/usr/local/bin/deepcool-digital-linux -m gpu -u 500 --keepalive 0

# Fixar página CPU com FAN (usando label Pump Fan explicitamente) em Fahrenheit
/usr/local/bin/deepcool-digital-linux -m cpu_fan --fan "Pump Fan" -f

# Ajuda
/usr/local/bin/deepcool-digital-linux --help
```

| Flag | Faixa / valores | Padrão | Descrição |
|---|---|---|---|
| `-m, --mode` | `auto`, `cpu`, `cpu_freq`, `cpu_fan`, `gpu`, `psu`, `vrm` | `auto` | Modo de exibição |
| `-u, --update` | `100..=5000` ms | `1000` | Intervalo de leitura dos sensores rápidos |
| `--page-interval` | `1..=3600` s | `5` | Segundos por página no modo `auto` |
| `--keepalive` | `0..=3600` s | `5` | Reenvio periódico do pacote idêntico (`0` = só mudança) |
| `-f, --fahrenheit` | flag | desligado | Converte °C → °F só na serialização (`D9=1`) |
| `--fan` | label não vazio | auto | Prioriza fan com esse label (ex.: `"CPU Fan"`, `"Pump Fan"`) |
| `-h, --help` | — | — | Imprime ajuda e sai com código `0` |

Argumentos inválidos saem com código `2` e mensagem explicativa (sem panic).

---

## Testes físicos de falha

O script `scripts/test-hardware.sh` automatiza os testes e imprime `PASS`/`FAIL` com código de saída
apropriado. Todos restauram `authorized=1` via `trap` mesmo se interrompidos.

### 1. Checagem geral de sensores e descoberta (sem root)
```bash
./scripts/test-hardware.sh check
```
Mostra o mapa `hwmon` atual, valores reais de cada sensor alvo, clock máximo das policies, GDDR6 %
do pool unificado, qual `hidrawN` é o CH270 e se há permissão de escrita.

### 2. Unplug / replug físico do cabo USB (sem root — rode e mexa no cabo)
```bash
./scripts/test-hardware.sh unplug-watch 45
```
Durante os 45 s, **despluge o CH270, aguarde ~3 s e repluge — de preferência em outra porta USB**
(o número `hidrawN` vai mudar). O script acompanha as transições e exige:
- Serviço continua `active` o tempo todo.
- `NRestarts` do systemd permanece **inalterado** (a reconexão acontece dentro do daemon, sem cair o processo).

### 3. Reset / re-enumeration USB lógico (com sudo — simula queda do barramento)
```bash
sudo ./scripts/test-hardware.sh usb-reset
```
Faz `authorized` `0` por 2 s e volta para `1` no dispositivo USB `3633:0016` (força desconexão e
re-enumeração USB completa). Exige log de `conectado em ...` em até 30 s.

### 4. Recarga do módulo `bc250_vrm` — muda `hwmonN` (com sudo)
```bash
sudo ./scripts/test-hardware.sh reload-vrm
```
Descarrega e recarrega `bc250_vrm` (`modprobe -r` + `modprobe`), imprimindo o diretório `hwmon`
antes e depois, e confirma que o serviço continua ativo sem reinícios do systemd.
Nossos FDs de `sysfs` pré-abertos **não seguram refcount do módulo** (verificado em `/proc/modules`:
`refcount=0` mesmo com FD aberto), então o `modprobe -r` não falha por `EBUSY` por causa do daemon.
Após a recarga, os FDs antigos retornam erro de leitura (`ENODEV`) e o worker VRM re-descobre o novo
`hwmonN` automaticamente (após 3 lotes inválidos), assim como o `SensorHub` após falhas consecutivas.

### 5. Desligamento durante instabilidade/stall USB (com sudo)
```bash
sudo ./scripts/test-hardware.sh sigterm-stall
```
Desautoriza o USB e imediatamente executa `systemctl stop` (envia `SIGTERM`). Mede o tempo de parada
e exige **< 8 s** (`TimeoutStopSec=8s`) e `ExecMainStatus=0` (retorno limpo de `main`, sem `SIGKILL` por timeout).
Na prática a parada ocorre em **~2 ms**, mesmo que a thread USB esteja bloqueada em `write()`.

### 6. Verificação de recursos e ausência de vazamentos
```bash
# Rode por alguns minutos e compare RSS, contagem de threads e FDs (devem ficar constantes)
PID=$(systemctl show -p MainPID --value deepcool-ch270.service)
echo "threads: $(ls /proc/$PID/task | wc -l) | fds: $(ls /proc/$PID/fd | wc -l)"
grep VmRSS /proc/$PID/status
systemctl show deepcool-ch270.service -p MemoryCurrent -p CPUUsageNSec -p TasksCurrent
```

---

## Diagnóstico rápido

| Sintoma | Causa provável | Solução |
|---|---|---|
| Log `sem permissão para abrir /dev/hidrawN` | Regra udev não aplicada ou grupo `deepcool` inexistente | Criar grupo `deepcool`, instalar regra e rodar `sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=hidraw` |
| Painel não muda / pisca entre telas estranhas | Outro daemon (`bc250d` com display habilitado ou instância manual antiga) escrevendo no mesmo CH270 | Parar a outra instância (`ps aux \| grep -E 'deepcool\|bc250d'`) |
| Painel continua em página antiga ao trocar `-m` | Instância manual rodando junto com o serviço systemd | Parar uma das duas (`sudo systemctl stop deepcool-ch270.service` para testar manual) |
| VRM em último valor congelado após recarga de módulo | Ainda dentro da janela de falhas/cooldown (até ~10 s) | Aguardar ~10 s; ver `./scripts/test-hardware.sh check` para conferir `hwmonN` novo |
| `systemd-analyze verify` avisa sobre `ExecStart` | Binário ainda não copiado para `/usr/local/bin` | Rodar o passo `sudo install -Dm755 ...` antes de `daemon-reload` |

---

## Remoção / desinstalação

```bash
sudo systemctl disable --now deepcool-ch270.service || true
sudo rm -f /etc/systemd/system/deepcool-ch270.service
sudo rm -f /etc/udev/rules.d/99-deepcool-ch270.rules
sudo rm -f /usr/local/bin/deepcool-digital-linux
sudo systemctl daemon-reload
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=hidraw
# Opcional (remover conta/grupo de serviço):
# sudo userdel deepcool && sudo groupdel deepcool
```

## Licença

GPL-3.0 (mesma licença do projeto original — ver `LICENSE`).
Código do projeto baseado em [Nortank12/deepcool-digital-linux](https://github.com/Nortank12/deepcool-digital-linux),
reescrito e especializado para AMD BC-250 + DeepCool CH270 DIGITAL.
