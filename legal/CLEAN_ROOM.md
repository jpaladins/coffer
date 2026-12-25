# Procedura clean-room

Coffer reimplementa il formato dei volumi VeraCrypt **senza usare il codice sorgente** di VeraCrypt o di TrueCrypt. Il codice VeraCrypt è distribuito con Apache 2.0 e, per le parti ereditate, con la TrueCrypt License 3.0, che non è una licenza libera riconosciuta. Copiarlo, tradurlo o parafrasarlo renderebbe Coffer un'opera derivata soggetta a quella licenza.

## Regole

1. Chi lavora al core (`core/`) **non apre** il codice sorgente di VeraCrypt né di TrueCrypt (repository, file `.c` / `.cpp` / `.h`, diff, snippet nei forum o nelle issue).
2. Fonti ammesse:
   - la documentazione pubblica di VeraCrypt (veracrypt.io, cartella `docs` dell'installazione), in particolare la specifica del formato del volume, le pagine sugli algoritmi, sulla derivazione delle chiavi, sul PIM e sui keyfile;
   - standard e paper degli algoritmi (IEEE 1619, FIPS 197, RFC 8018, RFC 9106, GOST R 34.11-2012, ecc.);
   - vettori di test pubblicati;
   - il comportamento di VeraCrypt osservato come **scatola nera**, cioè i container creati con il programma ufficiale e usati come oracolo nei test.
3. Ogni fonte consultata va annotata nel log qui sotto: data, URL o percorso, informazione presa.
4. Le pull request che toccano `core/` dichiarano: "Confermo di non aver consultato codice VeraCrypt/TrueCrypt".
5. Le dipendenze di terze parti devono avere licenza compatibile con GPLv3 (MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0). La verifica è automatica con `cargo deny`.

## Log fonti

| Data | Fonte | Informazione presa |
|---|---|---|
| 2026-11-04 | https://veracrypt.io/en/VeraCrypt%20License.html | Termini di licenza e restrizioni sul nome |
| 2026-11-04 | https://veracrypt.io/en/Release%20Notes.html | Argon2id introdotto in 1.26.29 |
| 2026-11-04 | https://veracrypt.io/en/Command%20Line%20Usage%20for%20Windows.html | Sintassi di `VeraCrypt Format.exe /create`, nomi di cifrari e hash per il corpus |
| 2026-11-04 | Comportamento osservato di VeraCrypt Format 1.26.29 | `argon2id` non accettato (`argon2` sì); PIM < 485 richiede password ≥ 20 caratteri; exFAT con Argon2 richiede il driver aggiornato |
| 2026-11-05 | https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification | Layout del boot sector exFAT, BootChecksum, voci di directory (0x85/0xC0/0xC1), EntrySetChecksum, timestamp e offset UTC, catene FAT e NoFatChain |
| 2026-11-05 | Microsoft "FAT32 File System Specification" (fatgen103) | Regola del numero di cluster per distinguere FAT12/16/32 (`coffer-vfs::detect`) |
| 2026-12-25 | Documentazione pubblica di Microsoft su NTFS (learn.microsoft.com: Master File Table, file stream, reparse point) e [MS-XCA] §2.5 (LZNT1) | Tag dei reparse point, compressione LZNT1 |
| 2026-12-25 | Documentazione pubblica del formato NTFS su disco (descrizione di record, attributi, indici, `$Secure`, `$LogFile`) | Struttura di record MFT, run list, indici ad albero, descrittori di sicurezza. Nessun codice di NTFS-3G o di altri driver è stato consultato |
| 2026-12-25 | Volumi NTFS creati da Windows con VeraCrypt Format (`corpus/ntfs-reference.ps1`), osservati byte per byte | Disposizione di un volume nuovo, valori di `$AttrDef`, tabella delle maiuscole, descrittori di sicurezza predefiniti; `chkdsk` come controllo |
| 2026-12-25 | Documentazione pubblica del formato ext4 su disco (docs.kernel.org, "ext4 Data Structures and Algorithms") | Superblocco, descrittori dei gruppi, inode, extent, directory, checksum. Nessun codice di Linux o di e2fsprogs è stato copiato o tradotto |
| 2026-12-25 | Volumi ext2/3/4 creati con `mke2fs`, osservati byte per byte | Disposizione di un volume nuovo e differenze tra le varianti del formato |
