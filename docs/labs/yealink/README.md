# Uji provisioning saat boot: Yealink SIP-T46U

Paket ini menargetkan satu Yealink **SIP-T46U** yang dipinjam untuk uji lab. Rusterisk menghasilkan profil Yealink bergaya SIP T-series; kompatibilitas model dan firmware ini belum diverifikasi. Catat versi firmware dan pastikan perangkat mendukung provisioning HTTPS, autentikasi HTTP Basic, serta sertifikat server yang dipakai.

## Siapkan jaringan lab

- Pakai PBX sementara, satu line SIP kosong di telepon, dan jaringan lab terisolasi. Jangan ubah DHCP produksi atau reset telepon yang masih dipakai. Uji ini memakai SIP UDP hanya di jaringan lab.
- Arahkan DNS lab `prov.pbx.test` ke IPv4 lab mesin PBX. Telepon harus memakai DNS lab dan bisa menjangkau host pada TCP `8443` (HTTPS) dan UDP `5060` (SIP). Jangan buka port `8081` ke jaringan: console lab ini hanya mendengarkan di loopback dan tidak dikonfigurasi untuk login.
- Salin [template PBX](rusterisk.lab.toml.example) dan [template proxy](Caddyfile.example) ke direktori kerja lab di luar repo sebagai `config.toml` dan `Caddyfile`. Ganti semua `192.0.2.10` dengan IPv4 lab mesin PBX dan ganti MAC contoh di `config.toml` dengan MAC telepon. Isi password SIP `7101` dengan nilai acak baru. Siapkan token provisioning terpisah, minimal 32 karakter URL-safe (`A–Z`, `a–z`, `0–9`, `_`, `-`). Jangan commit config lab atau simpan kedua kredensial di laporan.

## Jalankan PBX dan proxy

Dari direktori kerja lab, di PowerShell 7, masukkan token secara tersembunyi lalu jalankan binary Rusterisk yang sudah dibangun dan ada di `PATH`:

```powershell
$env:RUSTERISK_CONFIG = (Resolve-Path .\config.toml).Path
$env:RUSTERISK_PROVISION_LAB_YEALINK = Read-Host 'Token provisioning lab' -MaskInput
pbx-server.exe
```

Di terminal kedua, dari direktori yang sama, gunakan Caddy v2:

```powershell
caddy validate --config .\Caddyfile --adapter caddyfile
caddy run --config .\Caddyfile --adapter caddyfile
```

`tls internal` memakai CA lab Caddy. Distribusikan hanya sertifikat **root publik** CA ke telepon lewat mekanisme trust sertifikat yang didukung firmware; jangan distribusikan private key dan jangan matikan validasi sertifikat. Jika firmware tidak bisa mempercayai CA lab, ganti hostname contoh dan directive `tls` dengan nama dan sertifikat dari CA yang sudah dipercaya perangkat. Pakai nama yang sama di DNS dan URL provisioning.

## Uji boot

1. Pastikan line pertama kosong atau nonaktif tanpa akun SIP `7101`. Set **URL provisioning** ke `https://prov.pbx.test:8443/provision/` jika firmware menambahkan `<mac>.cfg` sendiri. Jika firmware mendukung URL file langsung, gunakan `https://prov.pbx.test:8443/provision/<mac>.cfg`, dengan 12 digit heksadesimal MAC huruf kecil tanpa pemisah. Username Basic adalah 12 digit MAC huruf kecil; password Basic adalah token provisioning. Jangan masukkan password SIP atau kredensial Basic ke URL.
2. Aktifkan opsi auto-provision saat boot jika firmware menyediakannya, lalu reboot. Jangan jalankan provisioning manual sebagai pengganti uji boot. Cek log akses Caddy untuk `GET /provision/<mac>.cfg` dengan status `200` setelah reboot. Permintaan file vendor umum bukan bukti keberhasilan. Jangan simpan isi profil atau header autentikasi.
3. Pastikan line `7101` muncul dan berstatus **Registered** tanpa dikonfigurasi manual. Cocokkan waktu dengan pesan PBX `endpoint registered` untuk `aor=7101`. Jika memeriksa status SIP secara lokal, cari `401 Unauthorized` diikuti `200 OK` untuk `REGISTER`; simpan statusnya saja, bukan capture mentah atau header `Authorization`.

| Bukti | Hasil aktual |
|---|---|
| Model dan versi firmware | |
| Cara perangkat memperoleh URL (manual atau DHCP lab) | |
| Waktu reboot dan zona waktu | |
| Waktu pengambilan profil MAC dan status HTTP | |
| Status line `7101` dan konfirmasi PBX | |

Uji lulus bila perangkat fisik mengambil **dan menerapkan** profil saat boot, lalu mendaftarkan `7101` tanpa pengisian akun SIP manual. URL manual menguji provisioning saat boot, **bukan** discovery DHCP. Untuk discovery, ulangi dari line dan URL yang belum disetel, dengan mekanisme DHCP vendor di jaringan lab, lalu catat hasilnya terpisah.

Setelah uji, hentikan PBX dan proxy, hapus token dari environment (`Remove-Item Env:RUSTERISK_PROVISION_LAB_YEALINK`), lalu cabut akses lab dari perangkat dan hapus config berisi kredensial. Jangan tandai [gerbang L2](../../operations.md#l2-acceptance-checklist) lulus sebelum bukti perangkat fisik tersedia.
