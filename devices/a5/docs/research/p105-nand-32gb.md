# The 32 GB iPad mini 1: its NAND package and FTL layout (read-only survey)

iPad mini 1 Wi-Fi, 32 GB, `iPad2,5` / `p105ap`, iOS 8.4.1 (12H321) restored with
Legacy iOS Kit the same day. Everything here was read with `apple_ppn` bound by hand
in **read-only** mode (`allow_write=N`, no FTL mounted, `apple_ftl.auto_mount=0`), on
the branch `ncau4-readonly` (PR #52 plus a 4-CAU read path). Nothing was programmed or
erased. Raw captures stay private (they hold user data); the numbers below are what
they show. Date of the capture: 2026-11-30.

## 1. Package

| Field | 16 GB reference (`040472P_HYNIX_B_`) | #58 (16 GB SanDisk) | **this iPad (32 GB)** |
|---|---|---|---|
| firmware (feature `0x9080`) | `040472P_HYNIX_B_` | `040471P_SNDSK_19` | **`040471P_SNDSK_19`** |
| 0x10 CAUs per CE | 2 | 2 | **4** |
| 0x14 cau address bits | 4 | 4 | 4 |
| 0x18 blocks per CAU | 1064 | 1056 | 1056 |
| 0x1c block address bits | 11 | 11 | 11 |
| 0x20 / 0x24 pages per MLC / SLC block | 256 / 128 | 256 / 128 | 256 / 128 |
| 0x28 page address bits | 8 | 8 | 8 |
| 0x34 page + metadata | 16448 | 16448 | 16448 |
| 0x38 (not in the spec) | 1 | 1 | **2** |

First 64 bytes of the parameter page:

```
50 50 4e 20 44 65 76 69 63 65 20 49 6e 66 6f 00  04 00 00 00 04 00 00 00 20 04 00 00 0b 00 00 00
00 01 00 00 80 00 00 00 08 00 00 00 01 00 00 00  02 00 00 00 40 40 00 00 02 00 00 00 10 00 00 00
```

The extra CAUs sit on the **same** chip enable: CAUs 2 and 3 answer through CE0 of
each bus with the unchanged row layout (`page | block << 8 | cau << 19 | slc << 23`).
So there are **8 banks**, `bank = cau · 2 + bus` as before (bank 0..7 =
(b0,c0) (b1,c0) (b0,c1) (b1,c1) (b0,c2) (b1,c2) (b0,c3) (b1,c3)).

Survey of page 0 of every block (8 × 1056): about 245 programmed blocks per bank
(fresh restore), 2–4 `0x61` (SLC) blocks at the top of each bank, `0x45` blocks
as in the bad lists below. No read errors.

## 2. VFL

VFL context: block **1055**, SLC, bank tables + header log. Live copy on banks 0–3
(65 pages each), banks 4–7's block 1055 erased (the alternate set, as 1062 on the
reference). Header (latest `0xffff` page):

| offset | value |
|---|---|
| 4 | LBAs reported: **7812500** (= 2 × 3906250, 32 000 000 000 bytes, LwVM's media size) |
| 8 | `0x100000` |
| 12, 14 | superblocks **1052, 1052** |
| 0x100 | context copies: (1055, bank 0..3), (1055, bank 4..7) |
| 0x200 + 32·n | log positions of bank tables **n = 0..7** (one per bank) |

Bank tables, u16[1056] each:

| bank | FTL | block 0 | 1051 | 1052 | 1053 | 1054 | 1055 | bad (`0xbffe`) |
|---|---|---|---|---|---|---|---|---|
| 0 | 1044 | `b002` FPart | free | free | boot | boot | VFL | 163 218 341 1039 1048 1049 |
| 1 | 1038 | `b002` FPart | free | free | boot | boot | VFL | 39 43 134 148 149 648 701 730 785 945 949; **651 `0xbffd`** |
| 2 | 1043 | bad | free | boot | boot | **`c101` signature** | VFL | 0 62 68 508 692 875 1048 1049 |
| 3 | 1044 | bad | FTL | boot | boot | `c105` syscfg | VFL | 0 431 508 596 609 610 655 721 |
| 4 | 1049 | free | FTL | boot | boot | `c105` syscfg | VFL | 175 582 |
| 5 | 1050 | free | FTL | boot | boot | `c104` diag | VFL | 376 |
| 6 | 1050 | free | FTL | boot | boot | `c104` diag | VFL | 483 |
| 7 | 1050 | free | FTL | free | boot | boot | VFL | 534 |

`0xbffe` equals the package's `0x45` blocks one to one on every bank. Bank 1 block 651
is **grown bad** (`0xbffd`) and reads normally: iOS retired it in its table only (spec
§3.5 describes exactly that path).

Superblocks: blocks 1..1051 (+ sb 0 with no blocks) = **1052**. 1016 are 8 banks wide,
31 are 7, 3 are 6, 1 is 5.

## 3. SFTL

- **VBA = sb · 8192 + o** (8 banks × 256 pages × 4 LBAs). Dense stripe as spec §3.3 with
  width up to 8: `lba_in_page = o % 4`, `bank_index = (o/4) % width`, `page = (o/4) / width`.
- **The unmapped VBA in the tree is `0xffffff`**, not `0x7fffff`. VBAs reach
  1052 · 8192 − 1 = `0x837fff`, so `0x7fffff` is a real address here (sb 1023, o 8191).
  The tree has 1411 runs at `0xffffff` and 94 runs with VBAs above `0x7fffff`. Anything
  that keeps `0x7fffff` as a sentinel, or VBAs in 23 bits, breaks on this package.
- Total mapped space: **7812516** = 7812500 + 16 hidden; LBA 7812515 in use by iOS
  (type 2, at VBA `0x7d421b`, sb 1002), as 3906265 on the reference.
- Context (sb 971, previous sb 896): 56 LBAs, weaves base + VBA, page 0 across banks
  0→7 then page 1:

  | VBA | section | contents |
  |---|---|---|
  | 0–3 | 1 base | `1`, `971`, last word `0x41c` = 1052 |
  | 4–7 | 2 stats | ends with 1052 |
  | 8–11 | 3 SB array | lens 512, 512, 28, 0 = 1052 entries |
  | 12–19 | 5 user sequences | 4 × 256 + 28 = 1052 |
  | 20–23 | 6 read counts | 1024 + 28 = 1052 |
  | 24–55 | 4 tree | 32 LBAs, 17 used (8572 runs), 15 empty |

  Same fixed 24 LBAs and `max(32, roundup(used, 16))` tree rule as the reference; the
  section sizes follow `ceil(bytes/4096)` rounded up to 4 (#51).
- SB array `valid` equals the tree's per-SB count on **all 1052** SBs (903 973 mapped).
  Types: 1 ×5, 3 ×204, 4 ×1 (sb 1002, open), 7 ×2 (896, 971), 8 ×1 (sb 0), 9 ×839.
- BTOC: last `nb` VBAs of the SB's capacity (sb 701, width 7: VBAs 7164..7167 of 7168,
  `nb` 4, flags `0x9`, `max_weave_add` 7164). **`nb` is 4, 8 or 12** here (flags 8/9,
  16, 24; 12 on 8 of 204 closed SBs): an 8192-LBA SB can need three pages of entries.
  The spec's "4 or 8" is the 16 GB media's; a reader takes any multiple of 4 up to 12.

Verified against page metadata (type 1/2, LBA field = the tree's LBA), every mapped LBA
of four whole superblocks: sb 1024 (VBAs above `0x7fffff`) 8187/8187, sb 1002 535/535,
sb 443 793/793, sb 701 (width 7) 7163/7163.

## 4. What a driver needs for this package

1. `apple_ppn`: CAUs per CE from the parameters (2 or 4); BBT and bring-up over all
   CAUs; bank range 0..7. (Done read-only on `ncau4-readonly`.)
2. SFTL: 8 banks; `SFTL_LBAS_PER_SB` 8192; 1056 blocks, 1052 SBs; VFL context at 1055
   with 8 bank tables; total LBAs 7812516.
3. **The unmapped sentinel and VBA width**: `0xffffff` on media; 24-bit VBAs. The
   in-memory "no mapping" value must not be `0x7fffff`.
4. LwVM: media size 32 000 000 000 (`lwvm.py`, `lwvm_validate.py` assume 16 000 000 000);
   chunk count and the partition bound scale with it; iOS's own validator (run offline,
   spec §6.6) must accept the planned header before anything is written.
5. Signature block `c101` on bank 2 block 1054: to be compared byte for byte (not yet
   read in full here).
6. LwVM's chunk is **32 MiB** on this media (iOS's property function, run offline:
   953 chunks of 32 MiB, usable end 31708962816), so the backup header is the last LBA
   of chunk 0, **LBA 8191** (byte-identical to LBA 0 here). LBA 4095 is simply unmapped;
   the installer's "the two LwVM header copies differ" came from reading 4095.

Signature block (bank 2 block 1054, SLC page 0): `xrmw` 0 6 1 1 0 2 2 0x20000 0 1 0
**16** 2, words at 32: `1, 0x600` -- identical to the reference.

## 5. Offline results (full dump, 2026-11-30, branch a5-32gb-nand)

`NANDTEST_GEO=8:1056,256,128 nandtest <full dump>` (64 segments, 34 GB, no failed read):

| suite | result |
|---|---|
| read side (VFL, scan, context, valid counts, golden context, golden BTOC, replay, whole map, LwVM) | 23/23 |
| `--write` | 39/39 |
| `--faults` | 55/55 |
| `--recover` | 8/8 |
| `--rung3` .. `--rung7` | 1, 1, 1, 3, 2 |
| `--lwvm` (this header -> 8 GiB Linux plan) | 23/23 |

Golden context: iOS's sb 971 rebuilt byte for byte (8328 normalised runs). Golden BTOC:
203 of 204 identical, sb 366 differs in one entry's `user` only (as on the reference).
Replay: sb 1002 (closed since) 7644, sb 96 (open) 7920; hidden LBA 7812515 ends at
`0xc1eef` (sb 96, bank 3 page 247 slot 3), its last write. Commits on the overlay load
with the same map digest; rung 7 reclaim + commit, moved LBAs read back.
`lwvm.py create ... --size 8G` on this header: iOS's validator accepts the plan.
