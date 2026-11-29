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
do commit indicado. Ajuste o caminho do Mach-O, que não acompanha o código:

```sh
git clone --no-recurse-submodules https://github.com/garvitsurana271/stambha.git ../stambha
git -C ../stambha checkout --detach cbd87be1764c0d3f4202af067c0bbb5b042fead5
cd xnu-host
rustup toolchain install 1.99.1 --profile minimal
cargo +1.99.1 test --locked -j2
cargo +1.99.1 run --locked -j2 -- --synthetic
cargo +1.99.1 run --locked -j2 -- ~/re/dc/bin/kernel-k27.macho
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
em uma página somente leitura para sem alterar a RAM. O hook para no
breakpoint do stub após `blr`: `998` lê a string NUL do guest por páginas
(máx. 4 KiB); `992` devolve a solicitação de parada/restart ao supervisor.
Não há HVC nem cast de VA guest para ler argumentos. O protótipo não
reinicia a CPU automaticamente.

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
`CONSOLE_WRITE:`, `ASSERT:` ou `PANIC:`. Escritas de console podem
completar uma linha iniciada em uma chamada anterior; prompts e o trecho
pendente no fim do run também são publicados. O log é exclusivo da
saída de console e do ciclo de vida, não um dump de todos os diagnósticos.

`xnu-host-state.json`, ao lado do log, é substituído por rename
atômico no início, durante a execução (aproximadamente uma vez por segundo
e após chamadas de console) e na parada. Campos:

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
ou lê o mesmo backing físico via `Host`. O caminho não guarda cache de
tradução de dados; cada completação usa as tabelas e controles atuais.

Isso cobre loads/stores inteiros comuns e pares, inclusive
`ldnp`/`stnp`, e loads/stores SIMD de registradores, em EL1 e
em RAM normal. Um acesso que cruza uma página valida as traduções antes
de copiar. Não é um host MMU geral:
o bootstrap baixo usa o mapeamento físico identidade, não há suporte
geral para VAs baixas não identidade, atômicas, aritmética SIMD via
fallback, MTE, MMIO, SMP nem coerência de código automodificável.
Uma recusa não é convertida em
exceção ARM recuperável pelo supervisor. Use apenas código confiável:
este protótipo não é um sandbox.

## Kernel real

Na VM Linux x86-64, ambos os binários de teste chegaram a `arm_init`.
O host só instala o hook quando encontra os símbolos Linux64, confirma
ABI 5 na imagem e chega a `PE_init_platform` após os fixups. As cópias
testadas de `kernel-k27.macho` e `kc-free.bin` geraram
`HOOK abi=5 pc=0xfffffff00ab27ca8`, que é um diagnóstico do host, não
uma mensagem do guest.

A árvore de dispositivos mínima agora descreve a CPU em execução,
a frequência do contador e o intervalo de `arm-io` que o bootstrap
espera. Com limites de 4.000.000 unidades e 70 s, ambos passaram da
configuração inicial do timer e pararam na atômica LSE
`ldadd w8, w8, [x1]` (`0xb8280028`, PC `0xfffffff009de205c`), em
`lck_grp_reference`. O k27 aposentou 4.919.102 instruções (709.333
blocos) e o KC aposentou 8.446.286 (1.800.259 blocos). Ainda não houve
mensagens de console do guest. O antigo PC do orçamento do k27,
`0xfffffff00a73b140`, testava um bit de um fixup encadeado, não uma
espera por dispositivo. Esta versão não foi testada no WSL nem mede
desempenho contra QEMU.
