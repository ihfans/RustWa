# ADR-0009: Enkripsi isi pesan dan media per tenant, dan retensi

- **Status:** Accepted (provisional)
- **Tanggal:** 2027-01-01
- **Pengambil keputusan:** Tim engineering RustWa; perlu persetujuan Security Owner (belum ditunjuk)
- **Terkait:** ADR-0002, ADR-0003, ADR-0004

## Konteks dan Masalah

Isi pesan, nama pengirim, dan file media tersimpan apa adanya di database dan object storage. Siapa pun yang memegang salinan database, bucket, atau disk bisa membacanya. Isi itu juga tersimpan selamanya.

## Opsi yang Dipertimbangkan

1. Enkripsi disk atau bucket saja.
2. Enkripsi opsional per tenant.
3. Enkripsi envelope yang selalu aktif untuk semua tenant.

## Keputusan

Opsi 3, dengan primitif ADR-0004 (XChaCha20-Poly1305, DEK per tenant yang dibungkus KEK). Opsi 1 tidak melindungi dump dan backup. Opsi 2 membuat jaminan bergantung pada pengaturan dan menambah jalur plaintext yang harus diuji selamanya.

### Enkripsi

- Dua tujuan DEK terpisah per tenant: `messages` dan `media`.
- Terenkripsi: `messages.payload`, `messages.sender_name`, `conversations.display_name`, `idempotency_keys.request_hash` dan `response`, `media_files.file_name`, serta isi file. Hash permintaan ikut dienkripsi karena pesan pendek bisa ditebak darinya.
- AAD mengikat ciphertext ke tenant, tabel, kolom, dan baris. Ciphertext yang dipindah ke baris atau tenant lain tidak bisa dibuka.
- Tetap terbaca: nomor telepon dan ID grup, arah, jenis pesan, status, waktu, ukuran, dan tipe MIME. Antrian, penyaringan, dan dedupe membutuhkannya.
- Tanpa master key, operasi yang menyentuh isi ditolak dengan `CAPABILITY_NOT_SUPPORTED`. Tidak pernah ada penyimpanan plaintext sebagai cadangan.
- Pesan antrian yang isinya tidak bisa dibuka gagal sendiri dengan `content_unreadable`, juga bila yang rusak file medianya; antrian lainnya berjalan terus.
- Baris yang isinya tidak bisa dibuka tetap muncul di daftar, event, dan webhook dengan `contents_unreadable` (nama kontak: `display_name_unreadable`, nama file: `file_name_unreadable`). Ini berbeda dari `contents_removed_at`. Master key yang hilang atau salah tetap menggagalkan seluruh permintaan, karena itu masalah instance.

### Peralihan dari data lama

1. **Expand (rilis ini).** Kolom `encrypted_*` ditambahkan. CHECK menolak plaintext di baris baru. Worker mengenkripsi baris dan file lama per kelompok kecil, bisa terputus dan dilanjutkan, juga oleh beberapa worker. Selama itu pembaca menerima kedua bentuk. Baris atau file yang gagal dicatat di log (hanya ID) dan dilewati; setelah tiga file gagal berturut-turut putaran berhenti, dan putaran berikutnya mulai sesudahnya.
2. **Contract (rilis berikutnya).** Setelah tidak ada lagi baris plaintext, migrasi baru menghapus kolom lama, indeks `*_plaintext_idx`, CHECK `*_no_new_plaintext`, format objek `PLAIN` dan `REPLACED`, serta kode backfill. Migrasi itu wajib gagal bila masih ada baris plaintext.

Versi server lama tidak bisa membaca baris terenkripsi dan tidak bisa menulis plaintext lagi. Hentikan semua proses versi lama sebelum migrasi ini dijalankan. Migrasi enkripsi dan migrasi retensi mengunci tabel `messages` selama berjalan, lebih lama bila tabelnya besar karena CHECK diperiksa dan indeks dibuat.

### Retensi

- Default 90 hari untuk isi dan file, 730 hari untuk metadata. Tenant mengubahnya lewat `/v1/retention/settings` (1 sampai 3650 hari) dengan izin `security.manage` dan step-up, dan setiap perubahan masuk audit log. Isi tidak pernah disimpan lebih lama daripada metadatanya.
- Tenant yang sudah ada saat migrasi mendapat masa tenggang 30 hari: sebelum `deletion_starts_at` tidak ada isi maupun metadata yang dihapus. Waktunya tersimpan di database dan tampil di API dan dashboard. Mengubah masa simpan tidak mengakhirinya.
- Nama kontak dihapus berdasarkan kapan nama itu diterima (`display_name_at`), bukan kapan percakapan terakhir aktif.
- Pesan yang dibalas atau diberi reaksi oleh pesan yang masih menunggu dikirim tidak dihapus dulu, karena provider membutuhkan ID-nya. Untuk itu target reaksi disimpan terbaca di `reaction_to_message_id`, sama seperti `reply_to_message_id`.
- Setelah masa isi: isi, nama pengirim, dan file dihapus; baris pesan tetap ada dengan `contents_removed_at`. Setelah masa metadata: barisnya dihapus.
- Pesan yang masih menunggu dikirim tidak pernah disentuh, dijaga juga oleh CHECK. Mengirim ulang pesan yang isinya sudah dihapus ditolak dengan alasan `contents_removed`.
- File yang masih dipakai pesan lain yang belum habis masanya tidak dihapus.
- Setiap worker menjalankan penghapusan setiap jam per kelompok 200 baris dengan `FOR UPDATE SKIP LOCKED`.

## Konsekuensi

**Positif:** salinan database, bucket, atau backup database tidak berguna tanpa master key; crypto-shredding tenant kini mencakup isi pesan dan file; data lama hilang dengan sendirinya.

**Negatif:** tidak ada pencarian SQL di dalam isi pesan; pencarian nanti butuh indeks buta atau indeks terpisah lewat ADR baru. Kehilangan master key berarti kehilangan semua isi pesan. File dienkripsi utuh di memori.

**Sisa risiko:** nomor telepon dan metadata tetap terbaca. Plaintext dari sebelum migrasi, dan isi yang sudah dihapus oleh retensi, masih ada di backup lama, arsip WAL, dan halaman tabel sampai backup kedaluwarsa dan `VACUUM` berjalan. Bila koneksi database worker putus tepat ketika ia menulis objek terenkripsi dan file itu dihapus pada saat yang sama, objek `.enc` tanpa baris bisa tertinggal; isinya tetap terenkripsi. File yang terkunci saat pemeriksaan bisa bertahan sampai pemeriksaan ulang 7 hari kemudian.
