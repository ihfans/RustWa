# ADR-0010: Data kontak tetap terbaca di database, catatan bebas terenkripsi

- **Status:** Accepted (provisional)
- **Tanggal:** 2027-01-02
- **Pengambil keputusan:** Tim engineering RustWa; perlu persetujuan Security Owner (belum ditunjuk)
- **Terkait:** ADR-0003, ADR-0004, ADR-0009

## Konteks dan Masalah

ADR-0009 mengenkripsi isi pesan. Kontak menyimpan data pribadi yang sama pekanya: nama, nomor, email, tanggal lahir. Bedanya, kontak harus bisa dicari menurut nama, nomor, dan email, disaring menurut tag dan status, dan nanti dipilih oleh segmen menurut kota, tanggal lahir, atau field kustom. Semua itu berjalan di SQL. Ciphertext dengan nonce acak tidak bisa dicari, diurutkan, atau dibandingkan.

## Opsi yang Dipertimbangkan

1. Semua kolom terenkripsi, pencarian di memori aplikasi.
2. Semua kolom terenkripsi, ditambah blind index (HMAC) untuk pencarian.
3. Kolom yang dicari atau disaring tetap terbaca, catatan bebas terenkripsi.

## Keputusan

Opsi 3.

Opsi 1 berarti mendekripsi seluruh kontak tenant untuk setiap pencarian. Opsi 2 hanya menjawab "sama persis". Awalan nama butuh satu HMAC per awalan, dan itu membocorkan frekuensi: nama yang umum mudah ditebak dari jumlah barisnya. Rentang (tanggal lahir, angka) tidak bisa sama sekali. Nomor telepon juga sudah terbaca di `messages` dan `conversations`, jadi menyembunyikannya di satu tabel saja memberi rasa aman yang keliru.

### Yang terbaca dan yang terenkripsi

- **Terbaca:** nomor telepon, semua identitas, nama, nama panggilan, email, perusahaan, jabatan, negara, kota, bahasa, zona waktu, tanggal lahir, field kustom, tag, status, dan consent. Dilindungi RLS, role database tanpa `BYPASSRLS`, dan permission `contact.read`.
- **Terenkripsi:** `contacts.encrypted_notes`, dengan DEK tenant untuk tujuan baru `contacts`. AAD mengikat ciphertext ke tenant, tabel, kolom, dan baris, sama seperti ADR-0009. Catatan adalah teks bebas: isinya tidak terduga, bisa sangat pribadi, dan tidak perlu disaring.

**Siapa pun yang memegang dump atau backup database bisa membaca nama, nomor, email, dan field kustom semua kontak.** RLS tidak menolong di sana. Perlindungannya adalah enkripsi disk dan backup, yang menjadi tugas operator.

### Tanpa master key dan catatan rusak

- Tanpa master key, menulis catatan ditolak dengan `CAPABILITY_NOT_SUPPORTED`. Kontak lainnya tetap berfungsi. Kontak yang punya catatan tampil dengan `notes: null` dan `notes_error: "CAPABILITY_NOT_SUPPORTED"`. Menghapus catatan tidak butuh kunci.
- Catatan yang tidak bisa dibuka tampil dengan `notes_error: "CONTENTS_UNREADABLE"` dan tidak pernah menggagalkan daftar.

### Pencarian di bawah RLS

Dengan RLS, PostgreSQL hanya memakai indeks untuk operator yang *leakproof*. `LIKE`, trigram (`pg_trgm`), dan operator array tidak termasuk, sehingga indeks GIN untuk nama tidak pernah dipakai oleh role aplikasi. Perbandingan teks biasa termasuk. Karena itu kata-kata dari nama, nomor, email, dan username disimpan sebagai baris di `contact_search_terms` (kolasi `C`) dan dicari dengan `>=` dan `<`.

Akibatnya pencarian cocok dengan awal kata, bukan bagian tengah kata, dan tidak memaafkan salah ketik. Menandai fungsi lain sebagai `LEAKPROOF` butuh superuser dan melemahkan jaminan RLS, jadi tidak dilakukan.

## Konsekuensi

**Positif:** pencarian dan segmen berjalan di SQL dengan indeks; kontak tetap bisa dipakai tanpa master key; catatan ikut dalam crypto-shredding tenant.

**Negatif:** dump database membuka data kontak. Tabel kata memperbanyak baris (beberapa baris per kontak) dan menambah kerja setiap kali nama, nomor, atau email berubah. Pencarian beberapa kata yang semuanya umum tetapi tidak pernah bersamaan adalah kasus terlambat.

**Sisa risiko:** pengguna bisa menulis data peka ke field kustom, yang terbaca; dokumentasi API mengarahkannya ke `notes`. Kontak yang dihapus hanya ditandai: identitas, kata pencarian, dan tag-nya hilang, tetapi baris dengan nama dan nomornya tetap ada sampai penghapusan permanen dibangun. Status consent belum dibawa ke kontak baru dengan nomor yang sama; itu harus selesai sebelum opt-out bisa dicatat.
