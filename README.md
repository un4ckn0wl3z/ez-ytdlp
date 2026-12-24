# ez-ytdlp

A small desktop app for [yt-dlp](https://github.com/yt-dlp/yt-dlp), written in Rust with [Dioxus](https://dioxuslabs.com). [ภาษาไทยอยู่ด้านล่าง](#ภาษาไทย)

- Video from 360p to 4K, or audio as MP3, M4A, Opus, FLAC or the original format
- Playlists: check a link, then pick the items you want
- Sites that need a login: log in inside the app, use your browser's cookies, or choose a `cookies.txt` file
- Portable: yt-dlp, ffmpeg and Deno are downloaded for you on first start
- English and Thai

## Install

Get the file for your system from [Releases](https://github.com/un4ckn0wl3z/ez-ytdlp/releases).

| System | File | Notes |
| --- | --- | --- |
| Windows | `ez-ytdlp-windows-x86_64.exe` | Needs the [WebView2 runtime](https://developer.microsoft.com/microsoft-edge/webview2/), which Windows 11 includes. |
| macOS 11+ | `ez-ytdlp-macos-universal.zip` | Unzip and open. |
| Linux | `ez-ytdlp-linux-x86_64.tar.gz` | Needs WebKitGTK: `sudo apt install libwebkit2gtk-4.1-0 libxdo3` |

The builds are not signed by a paid developer certificate, so Windows SmartScreen and macOS Gatekeeper warn on first start. On Windows choose **More info → Run anyway**. On macOS allow it under **System Settings → Privacy & Security**.

The first start downloads about 150 MB of tools. The app opens in Thai; the **English** button at the top switches it.

## Updates

On every start the app asks GitHub whether there is a newer release. If there is, **Update and restart** downloads it, replaces the program and opens it again; your settings and login stay. Nothing is installed until you press the button. Version 0.1.0 has no updater, so move on from it by downloading the new version by hand.

If the app cannot replace itself, for example in a folder you may not write to, it says so and gives the download link. On macOS, move the app to **Applications** first.

## Where things are kept

On Windows and Linux everything goes in an `ez-ytdlp-data` folder next to the program, so you can move the two together. If that place is read-only, and always on macOS, the app uses your user data folder instead:

- Windows: `%LOCALAPPDATA%\ez-ytdlp`
- macOS: `~/Library/Application Support/ez-ytdlp`
- Linux: `~/.local/share/ez-ytdlp`

**The folder can hold login cookies and tokens, unencrypted. Do not share it.** "Delete cookies" in the app removes the saved login.

**Update yt-dlp** fetches the newest yt-dlp; do that first when a site stops working. To refresh ffmpeg or Deno, delete them from the folder and restart the app.

## Logging in

Under **Login / cookies** choose a source:

- **Log in inside this app**: open the login page, log in, then close that window. The link can be changed for sites other than YouTube. Google sometimes refuses logins from embedded windows; use one of the other two then.
- **From browser**: log in there first. On Windows use Firefox, because Chrome and Edge encrypt their cookies.
- **cookies.txt**: a file in Netscape format, exported from your browser.

For a token, use **Extra yt-dlp options**, for example `--add-headers "Authorization:Bearer TOKEN"`.

## Build from source

Needs a recent stable Rust. On Debian or Ubuntu first run `sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev`.

```bash
cargo run --release
```

All the code is in `src/main.rs`; `build.rs` only sets the version shown next to the name. A release shows `v0.2.0`, while any other build shows something like `v0.2.0-dev (abc1234)`, where the last part is the commit. To publish a release, set `version` in `Cargo.toml`, then push a matching tag such as `v0.2.0`; GitHub Actions builds and uploads the files.

Download only what you have the right to download.

---

## ภาษาไทย

โปรแกรมหน้าต่างขนาดเล็กสำหรับ yt-dlp โหลดได้ทั้งวิดีโอ เสียง และ playlist

### ติดตั้ง

โหลดไฟล์ของระบบคุณจาก [Releases](https://github.com/un4ckn0wl3z/ez-ytdlp/releases) แล้วเปิดใช้ได้เลย ครั้งแรกโปรแกรมจะดาวน์โหลด yt-dlp, ffmpeg และ Deno ให้เอง ประมาณ 150 MB

- **Windows:** ถ้า SmartScreen เตือน ให้กด **More info → Run anyway** (ต้องมี WebView2 ซึ่ง Windows 11 มีมาให้แล้ว)
- **macOS:** ถ้าเปิดไม่ได้ ให้อนุญาตใน **System Settings → Privacy & Security**
- **Linux:** ติดตั้งไลบรารีก่อนด้วย `sudo apt install libwebkit2gtk-4.1-0 libxdo3`

### วิธีใช้

1. วางลิงก์ เลือกวิดีโอหรือเสียง แล้วกด **ดาวน์โหลด**
2. ถ้าเป็น playlist และอยากเลือกบางเพลง ให้กด **ตรวจสอบลิงก์** ก่อน แล้วติ๊กเลือก
3. ถ้าต้องล็อกอิน เปิดหัวข้อ **ล็อกอิน / คุกกี้** เลือก **ล็อกอินในโปรแกรม** ล็อกอินให้เสร็จแล้วปิดหน้าต่าง ถ้า Google ไม่ยอมให้ล็อกอิน ให้ดึงคุกกี้จาก Firefox หรือใช้ไฟล์ `cookies.txt`
4. ถ้าเว็บไหนเริ่มโหลดไม่ได้ ให้กด **อัปเดต yt-dlp** ก่อน

### อัปเดตโปรแกรม

ทุกครั้งที่เปิด โปรแกรมจะเช็กเวอร์ชันใหม่จาก GitHub ถ้ามี ให้กด **อัปเดตและเปิดใหม่** การตั้งค่าและคุกกี้ยังอยู่เหมือนเดิม และจะไม่ติดตั้งอะไรจนกว่าคุณจะกด ส่วนเวอร์ชัน 0.1.0 ยังไม่มีระบบนี้ ต้องโหลดเวอร์ชันใหม่เองหนึ่งครั้ง

บน macOS ให้ย้ายโปรแกรมไปไว้ใน **Applications** ก่อน

### ข้อมูลเก็บไว้ที่ไหน

บน Windows และ Linux ทุกอย่างอยู่ในโฟลเดอร์ `ez-ytdlp-data` ข้างตัวโปรแกรม ย้ายไปด้วยกันได้ ส่วน macOS อยู่ที่ `~/Library/Application Support/ez-ytdlp`

**โฟลเดอร์นี้อาจมีคุกกี้และ token ที่ไม่ได้เข้ารหัส อย่าส่งให้คนอื่น**

โหลดเฉพาะเนื้อหาที่คุณมีสิทธิ์โหลดเท่านั้น
