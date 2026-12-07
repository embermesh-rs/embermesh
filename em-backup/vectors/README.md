# Shared vectors for the encrypted backup file (`*.embackup`)

These files are the contract between `cargo xtask backup-seal` / `backup-open` and the web
flasher. The flasher repo copies them; both sides must open the envelope and get the tar back.

| File | What it is |
|---|---|
| `unicode-passphrase.embackup` | the sealed file: 48-byte header, AES-256-GCM ciphertext, 16-byte tag |
| `unicode-passphrase.tar` | what it decrypts to: the ustar backup archive (`board.txt`, `lfs.bin`, `bond.bin`, `.crc`) of an `xiao-nrf54l15`, made from made-up data, no real keys |
| `unicode-passphrase.key.hex` | the expected 32-byte AES key, 64 lowercase hex digits and a newline |

## Parameters

- Header: `EMBK`, version 1, kdf 1, m = 65536 KiB, t = 3, p = 1.
- Salt `a0a1a2a3a4a5a6a7a8a9aaabacadaeaf`, IV `b0b1b2b3b4b5b6b7b8b9babb` (fixed here so the file
  is reproducible; a real seal draws both fresh from the system CSPRNG every time).
- AAD: the first 48 bytes of the file.
- Key: Argon2id v1.3 of the **NFC** UTF-8 passphrase, the salt, 32 bytes of output.

## Passphrase

Typed (decomposed, NFD), as these code points:

    C r e U+0300 m e U+0020 b r u U+0302 l e U+0301 e U+0020 U+1F511

```
UTF-8 as typed (NFD): 43 72 65 cc 80 6d 65 20 62 72 75 cc 82 6c 65 cc 81 65 20 f0 9f 94 91
UTF-8 hashed  (NFC):  43 72 c3 a8 6d 65 20 62 72 c3 bb 6c c3 a9 65 20 f0 9f 94 91
```

In JavaScript: `"Crème brûlée \u{1F511}"`. It is "Crème brûlée" and a key
emoji; 14 code points after NFC. An implementation that hashes the typed bytes without
normalising derives another key and fails to open the file. The same passphrase typed in NFC
form must open it too.

## Checks done when they were made

- The key was derived and the file decrypted a second time with Node's `crypto.argon2Sync` and
  `aes-256-gcm`: same key, same tar.
- `cargo test -p xtask the_shared_vector_opens` opens the file, checks the key, and re-encrypts
  the tar with the same salt and IV to the same bytes. `cargo test -p em-backup --test vectors`
  parses the header and the tar with em-backup alone.

To make them again (after a format change only): `EMBERMESH_WRITE_VECTORS=1 cargo test -p xtask
write_the_vectors -- --ignored`.
