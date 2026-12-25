# Corpus di compatibilità VeraCrypt

Container creati con il programma ufficiale VeraCrypt e usati come **oracolo a scatola nera** nei test di Coffer (vedi `legal/CLEAN_ROOM.md`). L'output (`out/`) non è nel repository.

## Generazione

```powershell
powershell -ExecutionPolicy Bypass -File corpus\generate.ps1            # tutto
powershell -ExecutionPolicy Bypass -File corpus\generate.ps1 -Only pim  # solo le voci che corrispondono alla regex
```

Contenuto: 15 cifrari/cascate × SHA-512, AES × (SHA-256, Whirlpool, BLAKE2s-256, Streebog, Argon2id), una cascata con Argon2id, PIM 1 e 485, due keyfile, keyfile senza password, FAT32 da 64 MiB, exFAT, password UTF-8 (`pàsswörd€`). L'elenco completo con le credenziali è in `out/manifest.json`.

Note sulla versione verificata (1.26.29):
- `VeraCrypt Format.exe` accetta `/hash argon2` (oppure `blake2b-512`), ma **non** `argon2id`, che compare nella documentazione online della 1.26.30.
- Un PIM minore di 485 richiede una password di almeno 20 caratteri.
- Il formato exFAT richiede il driver VeraCrypt aggiornato: dopo un aggiornamento di VeraCrypt va riavviato il PC prima di creare volumi exFAT con Argon2id (verificato: dopo il riavvio `aes-argon2-exfat.hc` si crea correttamente).

## Contenuto noto (P2)

`populate.ps1` monta un container con VeraCrypt (non servono i permessi di amministratore), scrive un albero di file deterministico (file da 0 a 3 MiB, nomi Unicode e lunghi, 300 file in una directory, un file frammentato) e salva `out/content-<container>.json` con dimensione e SHA-256 di ogni file. I file vengono scritti da Windows, che fa da oracolo per i lettori FAT ed exFAT di Coffer.

```powershell
powershell -ExecutionPolicy Bypass -File corpus\populate.ps1 -File aes-sha512-fat-fat12.hc -Password coffer-test -Small
powershell -ExecutionPolicy Bypass -File corpus\populate.ps1 -File aes-sha512-fat.hc       -Password coffer-test
powershell -ExecutionPolicy Bypass -File corpus\populate.ps1 -File aes-sha512-fat-fat32.hc -Password coffer-test
powershell -ExecutionPolicy Bypass -File corpus\populate.ps1 -File aes-sha512-exfat.hc     -Password coffer-test
```

Nota: il montaggio da riga di comando di un volume Argon2id (`/hash argon2`) apre una finestra di dialogo nonostante `/s` e non viene popolato.

## NTFS

`ntfs-reference.ps1` (chiede una volta i permessi di amministratore) crea volumi NTFS con VeraCrypt Format, li riempie da Windows (file residenti, frammentati, compressi, sparsi, collegamenti, migliaia di file) e salva in `out/ntfs/` il contenuto visto da Windows. I volumi decifrati per i test si ottengono così:

```powershell
cd core; cargo run --release -p coffer-fs --example decrypt -- ..\corpus\out\ntfs\basic-64m.hc coffer-test ..\corpus\out\ntfs\img\basic-64m.img
```

I test di `coffer-ntfs` e `coffer-fs` li usano se ci sono, altrimenti li saltano. `NTFS_SEEDS` e `NTFS_FUZZ_SECS` allungano i test casuali e quelli sui volumi danneggiati. Le scritture si controllano con `verify-created.ps1`.

## ext2, ext3, ext4

`ext-linux.py` gira su Linux come amministratore (anche in WSL). `make` crea i volumi di riferimento, uno per ogni variante del formato, e li fa riempire dal kernel; `verify` controlla un volume scritto da Coffer con `e2fsck` e con il kernel, lo fa modificare a un utente normale e salva il risultato, che Coffer deve poi rileggere.

```powershell
cd core; cargo run --release -p coffer-fs --example raw -- ..\corpus\out\ext\coffer\new.img ..\corpus\out\ext\coffer\new.img.json ext4 stress; cd ..
wsl -d Ubuntu -u root sh corpus/ext-verify-all.sh
cd core; $env:EXT_BACK = "..\..\corpus\out\ext\coffer\back\new.img"; cargo test -p coffer-fs --test ext_reference
```

`raw` vuole un file `new.img` già della dimensione giusta. `ext-verify-all.sh` esegue tutto su copie dentro Linux: volumi di riferimento, controllo di ogni `coffer/*.img`, e in `coffer/back/` ciò che Linux ha modificato.

I test di `coffer-ext` e `coffer-fs` usano i volumi di riferimento se ci sono. `EXT_SEEDS` e `EXT_FUZZ_SECS` allungano i test casuali e quelli sui volumi danneggiati.

## Test

```powershell
$env:COFFER_CORPUS = "$PWD\corpus\out"
cd core; cargo test -p coffer-volume --release --test corpus -- --ignored --nocapture
```

## Volumi nascosti (passaggio manuale)

La riga di comando di VeraCrypt per Windows non crea volumi nascosti. Si creano una volta dalla GUI:

1. VeraCrypt → **Create Volume** → *Create an encrypted file container* → *Hidden VeraCrypt volume* → *Normal mode*.
2. File: `corpus\out\hidden-outer.hc`, dimensione 20 MB. Volume esterno: AES, SHA-512, password `outer-pass`, filesystem FAT.
3. Volume nascosto: AES, SHA-512, dimensione 5 MB, password `hidden-pass`, filesystem FAT.
4. Aggiungere a `out\manifest.json` le due voci seguenti:

```json
{ "file": "hidden-outer.hc", "password": "outer-pass",  "pim": 0, "keyfiles": [], "cipher": "AES", "prf": "SHA-512", "fs": "FAT", "size": 20971520, "kind": "standard" },
{ "file": "hidden-outer.hc", "password": "hidden-pass", "pim": 0, "keyfiles": [], "cipher": "AES", "prf": "SHA-512", "fs": "FAT", "size": 20971520, "kind": "hidden" }
```

VeraCrypt richiede password di almeno 20 caratteri solo con PIM < 485, quindi queste password vanno bene. Se la GUI chiede conferma per password brevi, accettare.
