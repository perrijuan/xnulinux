# Protótipo xnu-host com Stela

Primeiro marco do host em processo Linux x86-64: um PE em EL1,
TTBR1 com páginas de 4 KiB, leitura/escrita em VA alta e chamadas de
console e parada LINUX64 por `blr`. O QEMU TCG continua como linha de base.
Este workspace implementa o recorte ABI **5** do desenho; não altera nem
declara compatibilidade com o header ABI **3** da árvore xnulinux.

## Reproduzir no WSL2 `xnubuild`

Abra `wsl -d xnubuild` com Git, Rustup e `build-essential`. A partir da raiz
do checkout de xnulinux, clone o Stambha como diretório irmão, sem submódulos.
Se já tiver o clone em `../stambha`, pule o `git clone` e use o mesmo checkout
do commit indicado. Use o `kc-free.bin` como alvo principal: ele contém
os kexts, incluindo CoreCrypto. Ajuste o caminho da imagem, que não
acompanha o código:

```sh
git clone --no-recurse-submodules https://github.com/garvitsurana271/stambha.git ../stambha
git -C ../stambha checkout --detach cbd87be1764c0d3f4202af067c0bbb5b042fead5
cd xnu-host
rustup toolchain install 1.99.1 --profile minimal
cargo +1.99.1 test --locked -j2
cargo +1.99.1 run --locked -j2 -- --synthetic
cargo +1.99.1 run --locked --release -j2 -- --blocks 60000000 --seconds 240 ~/re/dc/bin/kc-free.bin
```

O Cargo usa as crates de `../../stambha/crates/` sem baixar os submódulos.
O `Cargo.lock` fixa as versões das dependências de registro, não o commit da
dependência local; mantenha o Stambha no commit acima. O teste sintético
reserva 2 MiB de RAM guest e não precisa de kernel, disco ou dispositivos.

```text
EL1 high-VA read/write OK
KPRINTF: xnu-host abi5 smoke
HALT: 0
```

O teste verifica o valor escrito pela CPU virtual na RAM física, o
retorno no LR e `x0=0` de KPRINTF. Um segundo teste verifica que a escrita
em uma página somente leitura dispara um abort ARM sem alterar a RAM e
só pode prosseguir depois que o guest alterar a permissão. O hook para no
breakpoint do stub após `blr`: `998` lê a string NUL do guest por páginas
(máx. 4 KiB); `992` devolve a solicitação de parada/restart ao supervisor.
Não há HVC nem cast de VA guest para ler argumentos. O protótipo não
reinicia a CPU automaticamente.

## Disco de boot PureDarwin

Use a imagem GPT/HFS+ e o `pd.conf` gerados pelo
[`mk-puredarwin-disk.sh` do AFK-surf/xnulinux](https://github.com/AFK-surf/xnulinux/blob/449d05544b1f64d4ca3a34b2eadc6b0f964351bc/scripts/mk-puredarwin-disk.sh):

```sh
bash /caminho/para/mk-puredarwin-disk.sh pd-root.tar.gz pd.img > pd.conf
cargo +1.99.1 run --locked --release -j2 -- \
  --disk pd.img --disk-config pd.conf \
  --boot-args 'amfi_get_out_of_my_way=1 lp-sip0=2050 bt-transport-override=10' \
  --blocks 80000000 --seconds 240 kc-free.bin
```

`--disk-config` lê apenas `ROOT_UUID` e `BOOT_UUID` (não executa o
arquivo). O primeiro seleciona a partição em `/chosen/root-matching`; o
segundo preenche `boot-uuid` e `apfs-preboot-uuid`, como no script de boot.
`--boot-args 'rd=disk0s1'`, por exemplo, acrescenta argumentos ao boot
(`-v -noprogress` continua sendo o padrão); não é necessário escolher
um número de disco quando o UUID da partição está em `pd.conf`.

Por padrão, `--disk` abre a imagem somente para leitura. O HFS+ pode
precisar gravar no journal já na primeira montagem do root, antes mesmo
da remontagem em escrita. Nesse caso, faça uma cópia descartável
(`cp --reflink=auto --sparse=always pd.img pd-run.img`) e execute com
`--disk pd-run.img --disk-rw`. A ABI de `XnuDisk` tem tamanho (821) e
leitura/escrita (820), mas não um código separado de flush; o host
sincroniza cada escrita antes de reportar sucesso.

## Console para o painel direito do voxl

```sh
cargo +1.99.1 run --locked -j2 -- --blocks 4000000 --seconds 45 ~/re/dc/bin/kc-free.bin
```

O log é cumulativo, em UTF-8, com flush a cada linha. A escolha do caminho
é `--console-log <caminho>`, depois `XNU_HOST_CONSOLE_LOG`, depois
`/mnt/c/Users/perri/xnulinux-emu/live/xnu-host-console.log` se o diretório
`live` existir, ou `./xnu-host-console.log` no diretório atual. No Windows,
o caminho padrão compartilhado é
`C:\Users\perri\xnulinux-emu\live\xnu-host-console.log`. O diretório deve
existir; use apenas um runner por diretório de log.

O leitor pode acompanhar o arquivo em append e usar `START`/`STOP`
para delimitar as execuções. Mensagens do guest têm prefixo `KPRINTF:`,
`CONSOLE_WRITE:`, `ASSERT:`, `PANIC:` ou `USER_ENTER:` (PC da primeira
entrada solicitada no EL0). O guest pode consultar stdin sem bloquear
via `CONSOLE_READ` (993); em um terminal, as linhas chegam ao pressionar
Enter. Escritas de console podem
completar uma linha iniciada em uma chamada anterior; prompts e o trecho
pendente no fim do run também são publicados. O log é exclusivo da
saída de console e do ciclo de vida, não um dump de todos os diagnósticos.

`xnu-host-state.json` fica ao lado do log, inclusive com `--console-log`.
É substituído por rename atômico no início, no máximo uma vez por segundo
durante a execução, e na parada. Campos:

| Campo | Formato |
|---|---|
| `ts` | Segundos Unix (UTC) |
| `phase` | `starting`, `running` ou `stopped` |
| `pc`, `el` | PC em string hexadecimal, EL como inteiro; `null` antes de criar a CPU |
| `retired`, `blocks` | Contadores inteiros acumulados da execução |
| `stop_reason` | Texto diagnóstico ou `null` |
| `last_console_line` | Última linha do guest, com prefixo, ou `null` |
| `kernel` | Caminho da imagem ou `--synthetic` |

Os limites padrão continuam sendo 100.000 unidades de trabalho (blocos
mais completações seriais) e 5 s. `--blocks` e `--seconds` permitem
aumentá-los para pesquisa. Nenhum hypervisor, framebuffer ou dispositivo
virtual é iniciado pelo xnu-host.

## Caminho de memória e limites

O fetch e a recuperação de estado na falha nativa são do `Machine`.
O Linux em ring 3 não pode instalar o espelho no endereço alto do k27;
esse endereço também está dentro da faixa que a API `Placement` do Stela
considera nativa, portanto apenas registrar `translation_helper` não
redireciona esse acesso. Após um #PF x86 e a parada correspondente do
engine no PC recuperado, o supervisor valida e completa a instrução
de dados em série: usa o walker MMU do Stela, confere permissões e escreve
ou lê o mesmo backing físico via `Host`. Isso vale também para acessos
do kernel a endereços baixos via TTBR0, por exemplo ao preparar a pilha
de um processo. O caminho não guarda cache de
tradução de dados; cada completação usa as tabelas e controles atuais.

Isso cobre loads/stores inteiros comuns, loads/stores SIMD com offset
imediato ou em registrador e pares inteiros e SIMD (inclusive
`ldnp`/`stnp`), em EL1 e em RAM normal. Um acesso que cruza uma página
valida as traduções antes de copiar. O fallback também cobre as atômicas
LSE em uma página de RAM, incluindo CAS/CASP, com execução serial em um
único PE. O CASP de
dois registradores de 64 bits exige CMPXCHG16B no host; o JIT só habilita
essa instrução quando detecta suporte. Os loads e stores exclusivos usam
o próprio monitor do Stela, inclusive para pares e `clrex`.

Os blocos x86 traduzidos ficam em uma arena de 8 MiB, com páginas
graváveis só durante a instalação ou atualização e executáveis no run.
Assim a recuperação de sinais verifica uma única faixa de código, em vez
de percorrer a lista de blocos. Isso reduz o custo no host, mas não evita
o #PF de cada acesso alto.

Não é um host MMU geral: o bootstrap baixo usa o mapeamento físico
identidade. Não há suporte geral para VAs baixas não identidade,
aritmética SIMD via fallback, MTE, MMIO, SMP nem coerência de código
automodificável. Falhas de tradução ou permissão encontradas pelo walker
ao classificar um #PF nativo de dados no TTBR1 em EL1 são entregues ao
guest como aborts ARM. O fallback continua validando a permissão antes
de cada escrita. Use apenas código confiável: este protótipo não é um
sandbox.

## Kernel real

Na VM Linux x86-64, ambos os binários de teste chegaram a `arm_init`.
O host só instala o hook quando encontra os símbolos Linux64 e confirma
ABI 5. Para o Mach-O com `__thread_starts`, aplica os rebases no endereço
de link com as chaves de PAC do guest e instala o hook na entrada de
`arm_init`, antes que o caminho Linux64 pule os fixups internos. Para o
KC, o kernel aplica seus fixups e o host instala o hook em
`PE_init_platform`. As cópias testadas geraram
`HOOK abi=5 pc=0xfffffff00ab27ca8`, que é um diagnóstico do host, não
uma mensagem do guest.

A árvore de dispositivos descreve um único núcleo de desempenho
(`cluster-type = 'P'`), com `reg` igual ao Aff1:Aff0 do MPIDR,
`compatible = "xnulinux,cpu"`, a frequência do contador e o intervalo
de `arm-io` que o bootstrap espera. `/chosen` informa a base e o tamanho
da RAM e recebe 256 bytes de entropia de `/dev/urandom`. Com o fallback
para store-release, pares SIMD desalinhados e loads literais em RAM normal, ambas as
imagens passaram pela inicialização do processador:

```text
KPRINTF: do_cacheid() - 32 bytes Unknown cache (I:16 D:16 (separate)), 1-way assoc, 16 bytes/line
KPRINTF: [processor_init] processor 0 belongs to processor set 0 of type 1
```

O host atende à chamada Linux64 822 (`RANDOM`) com `/dev/urandom`,
limitando a escrita a RAM gravável do guest. Na chamada 210
(`KERNEL_TABLES`), copia as entradas válidas da faixa do XNU para a raiz
TTBR1 do guest, sem alterar TTBR0. Com o nó `/defaults` e o suporte aos
loads acquire em VA alta, as duas imagens chegaram a
`KPRINTF: kprintf initialized` e `KPRINTF: kernel_bootstrap: vm_mem_bootstrap`.
O boot não encontrou o controlador de interrupções nem a interface de
debug da CPU. Mesmo assim, com os acessos vetoriais estruturados em uma
página e os acessos RCpc2 em VA alta, ambas avançaram pela inicialização
da VM, do alocador e das threads, até
`KPRINTF: kernel_bootstrap_thread: sched_startup`.

O serviço 811 (`PREEMPTED`) cede a thread do host ao agendador Linux.
O 810 (`IDLE`) espera até o prazo informado, limitado a 20 ms e ao
orçamento de tempo do run; não dorme com timer vencido ou IPI pendente.
O próprio guest mantém `vint` e entrega o timer ao retornar; nesse
caminho Linux64 não se injeta IRQ nem se executa WFI. O serviço 812
(`WALLCLOCK`) escreve segundos e nanossegundos UTC, separado do
contador monotônico do guest.

Tal como `xnu.ko`, o host passa `-noprogress`: sem framebuffer,
o desenho da barra de progresso na inicialização do IOKit não se aplica.
As duas imagens passaram de `sched_startup` e chegaram a `PE_init_iokit`.
O fallback também recupera acessos SIMD estruturados que cruzam páginas
de RAM, validando ambas antes de alterar dados. O perfil de boot informa
blocos de 64 bytes para `DC ZVA`, o passo usado pelo `bzero` do XNU.
Com isso, o k27 passou dos pânicos do alocador após as mensagens de
versão do iBoot e chegou à inicialização de buffers do BSD.
Com `/options` e o banco NVRAM em branco em `/chosen`, como no `xnu.ko`,
o k27 também inicializou o IONVRAM e as threads de rede. O Mach-O
avulso então parou em `aes_encrypt_key128`, chamado pelo TCP, com
`g_crypto_funcs` nulo. O KC inclui o CoreCrypto e imprimiu que os
autotestes passaram. Durante a atualização do resumo dos kexts, o
`_bzero` gera um abort de permissão de escrita de nível 3 em uma
página alocada pelo guest. Como no `xnu.ko`, é o XNU que resolve o
fault e tenta novamente, sem mudar as proteções dos segmentos ou
forçar a escrita no host. Com isso, o KC passou pela inicialização de
rede, pelos autotestes do Skywalk e pela configuração da interface `lo0`.
Sem disco anexado, as consultas de tamanho do disco e do RAM disk retornam
zero, como no `xnu.ko`; o KC chega à espera pela mídia raiz. Com uma única
CPU, o host não injeta uma interrupção para o IPI sinalizado pelo guest.
O host pode acordar um `WFE` para que o XNU continue verificando a condição
de espera, sem acordar um `WFI`.
Nenhuma das imagens concluiu o boot. Esta versão não foi testada no WSL
nem mede desempenho contra QEMU.
