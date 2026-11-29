# Protótipo xnu-host com Stela

Primeiro marco do host em processo Linux x86-64: um PE em EL1,
TTBR1 com páginas de 4 KiB, leitura/escrita em VA alta e duas chamadas
LINUX64 por `blr`. Não substitui o QEMU TCG, que continua como linha de base.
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

Isso cobre somente loads/stores inteiros comuns e pares em EL1, em RAM
normal, sem atravessar páginas por elemento. Não é um host MMU geral:
o bootstrap baixo usa o mapeamento físico identidade, não há suporte
geral para VAs baixas não identidade, atomics, SIMD, MTE, MMIO, SMP nem
coerência de código automodificável. Uma recusa não é convertida em
exceção ARM recuperável pelo supervisor. Use apenas código confiável:
este protótipo não é um sandbox.

## Kernel real

Na VM Linux x86-64, usando um checkout local do mesmo commit do Stambha,
o `kernel-k27.macho` passou da primeira escrita de
pilha de `_arm_init` (`0xfffffff00a73b06c`) e parou por orçamento, sem
exceção ARM: 744.022 instruções aposentadas, 60.052 blocos do Stela
e 39.948 operações completadas pelo fallback serial. PC final
`0xfffffff00a73b140`: `0xb7f003ec` (`tbnz x12, #62, 0xfffffff00a73b1bc`).
O orçamento padrão limita a soma de blocos e completações a 100.000, ou
5 s de relógio do host. O k27 ainda usa o boot sintético do smoke anterior;
não se injeta o hook ABI, nem se afirma que o kernel terminou o boot.
Este commit não foi executado em WSL e não mede desempenho contra QEMU.
