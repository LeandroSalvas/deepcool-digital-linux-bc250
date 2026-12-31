# deepcool-digital-linux — AMD BC-250 + DeepCool CH270

Daemon Linux leve e autônomo que exibe a telemetria de uma placa **AMD BC-250** no painel de
7 segmentos do gabinete **DeepCool CH270 DIGITAL** (`USB HID 3633:0016`, protocolo Gen 2 de 64 bytes).

Foi especializado para **uma única plataforma e um único dispositivo** (origem:
[Nortank12/deepcool-digital-linux](https://github.com/Nortank12/deepcool-digital-linux)):

- **Faz uma coisa só:** lê sensores da BC-250 e envia as páginas de telemetria para o visor do CH270.
- **Não controla hardware:** não ajusta ventoinhas, curvas de fan, governor de CPU nem clocks, e nunca
  escreve em `sysfs` ou `procfs`.
- **Convive com o resto do sistema:** pode rodar junto com `cyan-skillfish-governor-smu` e com o
  `bc250d` (BC-250 Control Center) — eles cuidam de fan/governor/SMU, e nenhum deles escreve no CH270.
  A única coisa que disputa o visor é **outra instância deste mesmo daemon** aberta ao mesmo tempo.
- **Dependências mínimas:** apenas [`libc`](https://crates.io/crates/libc) e
  [`signal-hook`](https://crates.io/crates/signal-hook) (`default-features = false`, sem código C).

---

## O que aparece no painel

No modo padrão `auto`, o visor cicla **3 páginas a cada 5 s** (configurável com `--page-interval`),
lendo os sensores rápidos a cada **1 s** (`-u`). Cada página preenche apenas os campos que aparecem
naquela tela (o restante vai zerado no pacote):

| Ordem | Página no visor | `TEMP.` | `POWER` | `USAGE` | `FREQ.` / `FAN` |
|---|---|---|---|---|---|
| 1ª | **CPU** (`D6=2`) | `Tctl` (`k10temp`) | Potência PPT da APU (`amdgpu` `power1_average`, W) | Uso total da CPU (%) | Maior clock entre os núcleos (`policy*/cpuinfo_avg_freq`, MHz) |
| 2ª | **GPU** (`D6=4`) | `edge` (`amdgpu`, °C) | Consumo do rail GPU medido no VRM (`bc250_vrm` `power2_input`, W) | Uso da GPU (`gpu_busy_percent`, %) | Clock `sclk` (`amdgpu` `freq1_input`, MHz) |
| 3ª | **VRM / GDDR6 / FAN** (`D6=5`, rótulo físico `PSU`) | Maior temperatura entre `CPU VRM Temp` e `GPU VRM Temp` (°C) | Potência do rail GPU (`power2_input` do `bc250_vrm`, W) | Memória GDDR6 unificada em uso (%) | RPM do fan/bomba selecionado |

> **Sobre o rótulo `PSU` na 3ª página:** o firmware do CH270 imprime fisicamente `PSU` nessa tela, mas
> a BC-250 não expõe sensor de potência total da fonte. Por isso reutilizamos essa página para mostrar
> **temperatura dos VRMs, potência do rail GPU, memória GDDR6% e RPM do fan**.

### Por que GDDR6 usa `/proc/meminfo`?

A memória da BC-250 é **unificada** (CPU e GPU dividem o mesmo pool GDDR6). Os arquivos
`mem_info_vram_*` do driver `amdgpu` mostram apenas o *carveout* fixo de 512 MiB reservado no boot,
não o uso real da memória. Por isso o percentual de GDDR6 é calculado como
`(MemTotal − MemAvailable) / MemTotal` de `/proc/meminfo` — a mesma ocupação que você vê no `free -h`.

### Seleção da ventoinha (fan em `0 RPM`)

Nesta BC-250, o canal `CPU Fan` (`fan1` do `nct6686`) frequentemente lê `0 RPM` porque a bomba do water
cooler está ligada em `Pump Fan` (`fan2`, ~1300 RPM). Para não exibir `0` à toa, o daemon escolhe o
canal nesta ordem de prioridade:

1. Label passado em `--fan <LABEL>` (exato *case-insensitive*, depois por substring);
2. `CPU Fan` com `RPM > 0`;
3. `Pump Fan` com `RPM > 0`;
4. Qualquer outro fan com `RPM > 0` (o de maior RPM);
5. Fallback: `CPU Fan` → `Pump Fan` → menor índice existente (ainda que em `0 RPM`).

Um `0 RPM` lido com sucesso é exibido como `0` (valor real). Falhas de leitura preservam o último valor válido.

### Modos fixos (`-m`)

- `auto` *(padrão)*: cicla CPU → GPU → VRM/GDDR6/FAN.
- `cpu` / `cpu_freq`: fixa a página CPU com `FREQ.` (`D6=2`).
- `cpu_fan`: fixa a página CPU mostrando **RPM do fan** no 5º campo (`D6=3`).
- `gpu`: fixa a página GPU (`D6=4`).
- `psu` / `vrm`: fixa a página VRM + GDDR6% + FAN (`D6=5`).

---

## Instalação rápida (CachyOS / Arch, copiar e colar)

Pré-requisitos: kernel com suporte à BC-250 (módulos `bc250_vrm`, `k10temp`, `amdgpu`, `nct6686`
carregados — verificável com `./scripts/test-hardware.sh check`) e o pacote `rust`.

Os arquivos prontos de integração estão em `deploy/`:
- `deploy/99-deepcool-ch270.rules` — regra udev restrita ao `3633:0016` (`MODE="0660"`, `GROUP="deepcool"`,
  `TAG+="uaccess"`, sem filtro `ACTION` para valer também em `udevadm trigger`).
- `deploy/deepcool-ch270.service` — serviço systemd rodando como usuário `deepcool` (sem root), com
  hardening e limites de recursos.

```bash
# 1. Instala toolchain Rust (se ainda não tiver)
sudo pacman -S --needed rust

# 2. Build release (binário ~378 KB, panic=abort, LTO, strip)
cargo build --release

# 3. Instala o binário em /usr/local/bin
sudo install -Dm755 target/release/deepcool-digital-linux /usr/local/bin/deepcool-digital-linux

# 4. Cria grupo e usuário de sistema sem privilégios "deepcool" (idempotente)
sudo groupadd -f -r deepcool
id -u deepcool >/dev/null 2>&1 || sudo useradd -r -g deepcool -M -s /usr/bin/nologin -c "DeepCool CH270 daemon" deepcool

# 5. Aplica a regra udev sem precisar desplugar o cabo
sudo install -Dm644 deploy/99-deepcool-ch270.rules /etc/udev/rules.d/99-deepcool-ch270.rules
sudo udevadm control --reload-rules
sudo udevadm trigger --subsystem-match=hidraw
ls -l /dev/hidraw*   # esperado no CH270: crw-rw---- root deepcool

# 6. Instala e inicia o serviço systemd
sudo install -Dm644 deploy/deepcool-ch270.service /etc/systemd/system/deepcool-ch270.service
sudo systemctl daemon-reload
sudo systemctl enable --now deepcool-ch270.service

# 7. Confere status e logs (esperado: "ch270: conectado em /dev/hidrawN")
systemctl status deepcool-ch270.service
journalctl -u deepcool-ch270.service -f
```

**Depois de recompilar uma nova versão do código**, basta atualizar o binário e reiniciar o serviço:
```bash
cargo build --release
sudo install -Dm755 target/release/deepcool-digital-linux /usr/local/bin/deepcool-digital-linux
sudo systemctl restart deepcool-ch270.service
```

**Permissão para rodar manualmente sem `sudo`:** o nó `/dev/hidrawN` pertence a `root:deepcool` com
modo `0660`. Para o seu usuário abrir o dispositivo diretamente no terminal, adicione-o ao grupo:
`sudo usermod -aG deepcool "$USER"` e faça **logout/login**.

---

## Uso manual e opções de linha de comando

> **Importante:** antes de rodar manualmente no terminal, pare o serviço para não haver **dois processos
> escrevendo no mesmo visor** (o painel ficaria alternando páginas de forma caótica):
> ```bash
> sudo systemctl stop deepcool-ch270.service
> # teste o que quiser em primeiro plano (Ctrl+C encerra limpo); depois reative com:
> # sudo systemctl start deepcool-ch270.service
> ```

Exemplos:

```bash
# Modo auto padrão (cicla CPU -> GPU -> VRM/GDDR6/FAN a cada 5 s)
/usr/local/bin/deepcool-digital-linux

# Fixar página GPU atualizando sensores a cada 500 ms, sem keepalive
/usr/local/bin/deepcool-digital-linux -m gpu -u 500 --keepalive 0

# Página CPU com RPM do fan, forçando o canal "Pump Fan" e temperatura em °F
/usr/local/bin/deepcool-digital-linux -m cpu_fan --fan "Pump Fan" -f
```

| Flag | Valores aceitos | Padrão | Descrição |
|---|---|---|---|
| `-m, --mode` | `auto`, `cpu`, `cpu_freq`, `cpu_fan`, `gpu`, `psu`, `vrm` | `auto` | Página fixa ou rotação automática |
| `-u, --update` | `100..=5000` (ms) | `1000` | Intervalo de leitura dos sensores rápidos |
| `--page-interval` | `1..=3600` (s) | `5` | Tempo de cada página no modo `auto` |
| `--keepalive` | `0..=3600` (s) | `5` | Reenvio periódico do pacote idêntico (`0` = só quando muda) |
| `-f, --fahrenheit` | — | desligado | Exibe °F (`D9=1`), convertendo só na serialização |
| `--fan` | label não vazio | auto | Força um canal de fan específico pelo `*_label` (ex.: `"Pump Fan"`) |
| `-h, --help` | — | — | Imprime ajuda e sai com código `0` |
| `-V, --version` | — | — | Imprime a versão (ex.: `deepcool-digital-linux 1.0.0`) e sai com código `0` |

Argumentos inválidos ou fora da faixa saem com **código `2`** e mensagem explicativa (sem panic).
O parser aceita apenas `--flag valor` (não usa `--flag=valor`).

---

## Comportamento em falhas do dia a dia

- **Desplugar USB, trocar de porta ou reset do barramento USB:** detectado instantaneamente via `poll`
  (`POLLERR`/`POLLHUP`), fecha o descritor antigo na hora (sem vazar FDs) e tenta reconectar com backoff
  `1 → 2 → 4 → 8 → 16 → 30 s` (volta para `1 s` após 30 s estáveis). Se o kernel atribuir outro número
  `hidrawN`, ele encontra o dispositivo pelo `HID_ID` (`3633:0016`) e confere `major:minor` antes de abrir.
- **Logs sem flood:** mensagens só são emitidas em transições de estado/categoria de erro — o journal
  não enche enquanto o cabo estiver desplugado.
- **Recarga do módulo `bc250_vrm` (`hwmonN` muda de número):** sensores são descobertos pelo campo `name`
  e `*_label` (ignorando `nvme` e `hidpp_battery_*`), nunca por `hwmon3`/`card1` fixos. Após leituras
  inválidas consecutivas, o daemon re-descobre e reabre os FDs sozinho. Os FDs de `sysfs` abertos **não**
  seguram refcount do módulo, então não impedem `modprobe -r bc250_vrm`.
- **Lentidão SMBus e bug `797` do controlador VRM:** cada leitura do `bc250_vrm` faz transação I²C real
  (15–35 ms, com picos) e, quando o barramento trava, pode devolver a palavra `797` repetida. Por isso o
  VRM é lido numa **thread separada a cada 2 s**: confere tensão `VIN` (`9–14 V`), aceita temperaturas só
  em `1..=150 °C` e potência em `0..=250 W`, mantém o último valor bom em caso de lote inválido e re-descobre
  o hardware após 3 lotes ruins seguidos. Potências exibidas são arredondadas para W inteiros.
- **Fallback seguro nos sensores rápidos:** o painel de 7 segmentos não mostra `--`. Temperaturas fora de
  `-20..=125 °C`, potência PPT `> 500 W`, `gpu_busy > 100%`, clocks `> 10.000 MHz` ou fan `> 20.000 RPM`
  preservam o último valor válido (`0` até a primeira leitura válida).
- **Desligamento (`SIGTERM` / `SIGINT` / `Ctrl+C`):** handlers registrados com flag atômica + self-pipe
  não-bloqueante acordam o `poll` na hora. O `main` retorna `ExitCode` `0` **sem dar `join`** na thread USB
  (onde `write()` pode ficar preso até 5 s no kernel durante uma transação defeituosa).

---

## Arquitetura e consumo real de recursos

- **3 threads apenas:**
  - `main`: lê sensores rápidos com `pread` em FDs pré-abertos (sem `open` nem alocação de heap por ciclo),
    rotaciona páginas e publica pacotes de 64 bytes num slot protegido por mutex.
  - `ch270-usb`: única dona do `File` hidraw (`O_WRONLY | O_NONBLOCK | O_CLOEXEC`), faz *dirty-check*
    (só envia quando os bytes mudam, ao trocar de página/reconectar ou no keepalive) e gerencia reconexão.
  - `bc250-vrm`: worker SMBus/I²C de 2 s em canal próprio, publicando via `AtomicI32` sem locks.
- **Segurança em release:** `panic = "abort"`, `opt-level = "z"`, LTO, strip; fora de testes o código tem
  `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`.
- **Medição real em execução no serviço systemd** (AMD BC-250, modo `auto` padrão, 13 min contínuos):
  - **3 threads**, **RSS ~2,6 MB** (pico de cgroup `MemoryPeak` ~2,6 MiB), **0 reinícios**.
  - **~2,0 s de CPU total acumulada em 13 min** (~0,26% de um núcleo).
  - **~35 FDs abertos** com o USB conectado (16 `policy*` de CPU + 12 sensores pré-abertos + 3 stdio +
    3 do self-pipe de sinais + 1 `hidraw`; varia apenas com o nº de threads da CPU).
- **Por que os limites de `deploy/deepcool-ch270.service` são assim:**
  - `CPUWeight=10` (e não `CPUQuota` baixo): cede prioridade sob carga pesada sem fatiar o tempo de CPU em
    cotas minúsculas que quebrariam o ritmo das transações SMBus.
  - `MemoryMax=32M` e `TasksMax=16`: mais de 10× a memória real usada e espaço de sobra para as 3 threads.
  - `LimitNOFILE=128`: folgado para os ~35 FDs do processo.
  - `DevicePolicy=closed` + `DeviceAllow=char-hidraw rw` com `PrivateDevices=no`: mantém `/dev` montado
    para o daemon achar novos `hidrawN` após replug, liberando escrita/leitura **somente** em dispositivos
    da classe `hidraw` (além dos pseudo-dispositivos padrão como `/dev/null`).
  - `After=local-fs.target` + `Restart=always`: evita ciclo de ordenação com `multi-user.target` e sobe
    cedo — se o CH270 ainda não enumerou, ele conecta sozinho quando aparecer.

---

## Testes e validação

### Testes unitários e estáticos (sem hardware)

```bash
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

São **62 testes unitários** cobrindo parser de CLI, layout/checksum dos pacotes de 64 bytes, dirty-check,
backoff, classificação de erros USB, descoberta/escolha de fan/canais, anti-wedge `797` do VRM, parsing
de `/proc/stat` e `/proc/meminfo` e sinais com self-pipe.

### Testes físicos no hardware (`scripts/test-hardware.sh`)

Imprimem `PASS`/`FAIL` e retornam código de saída adequado. Nos testes que mexem em `authorized` do USB,
um `trap` restaura `authorized=1` mesmo se o script for interrompido.

| Comando | Precisa root? | O que testa |
|---|---|---|
| `./scripts/test-hardware.sh check` | Não | Mapa `hwmon` real, leituras atuais de todos os sensores, clock máximo, GDDR6 %, qual `hidrawN` é o CH270 e permissão de escrita |
| `./scripts/test-hardware.sh unplug-watch 45` | Não | Desplugar o CH270 ~3 s e replugar (de preferência em outra porta USB) durante 45 s: serviço segue `active` e `NRestarts` não muda |
| `sudo ./scripts/test-hardware.sh usb-reset` | Sim | Derruba `authorized` por 2 s (re-enumeração USB completa) e exige log de reconexão em até 30 s |
| `sudo ./scripts/test-hardware.sh reload-vrm` | Sim | Faz `modprobe -r` + `modprobe bc250_vrm` (muda `hwmonN`) e confirma que o serviço continua ativo sem reinício do systemd |
| `sudo ./scripts/test-hardware.sh sigterm-stall` | Sim | Desautoriza o USB e roda `systemctl stop` na sequência: exige parada em `< 8 s` com `ExecMainStatus=0` |

Para acompanhar recursos por conta própria:
```bash
PID=$(systemctl show -p MainPID --value deepcool-ch270.service)
echo "threads: $(ls /proc/$PID/task | wc -l)"
sudo ls /proc/$PID/fd | wc -l
grep VmRSS /proc/$PID/status
```

---

## Solução de problemas

| Sintoma | Causa provável | Solução |
|---|---|---|
| Log `dispositivo 3633:0016 não encontrado` | Cabo USB solto, porta/hub com problema ou PID/VID diferente | Conferir com `lsusb -d 3633:0016`; replugar o cabo USB interno do painel |
| Log `sem permissão para abrir /dev/hidrawN` | Regra udev não aplicada, grupo `deepcool` faltando ou serviço rodando com outro usuário | Refazer os passos 4–6 da instalação; checar `ls -l /dev/hidraw*` e `systemctl show -p User,Group deepcool-ch270.service` |
| Painel piscando ou trocando de página fora do ritmo de 5 s | Mais de uma instância de `deepcool-digital-linux` aberta (ex.: teste manual junto com o serviço) | Rodar `pgrep -a deepcool-digital-linux` e encerrar a instância extra |
| Painel continua com `-m` antigo depois de editar a unit systemd | Esqueceu `daemon-reload` / restart | `sudo systemctl daemon-reload && sudo systemctl restart deepcool-ch270.service` |
| `FAN` sempre em `0 RPM` | Foi fixado `--fan` num canal parado (como `CPU Fan` a 0 RPM) | Remover `--fan` para usar a seleção automática ou passar `--fan "Pump Fan"` |
| Temperatura/potência de VRM congelada por alguns segundos após recarregar módulo ou pico SMBus | Janela de detecção de falhas e re-descoberta em andamento | Aguardar até ~10 s; se persistir, rodar `./scripts/test-hardware.sh check` |
| `systemd-analyze verify` reclama de `ExecStart` | Binário ainda não copiado para `/usr/local/bin` | Rodar o passo 3 da instalação antes de `daemon-reload` |

---

## Desinstalação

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

GPL-3.0 — ver `LICENSE`.
Derivado de [Nortank12/deepcool-digital-linux](https://github.com/Nortank12/deepcool-digital-linux),
reescrito e reduzido exclusivamente para **AMD BC-250 + DeepCool CH270 DIGITAL**.
