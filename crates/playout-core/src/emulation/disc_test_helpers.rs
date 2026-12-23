// Synthetic disc images for tests (disc-id, texture packs): tiny ISO 9660 volumes with chosen files, no game data.

const SECTOR: usize = 2048;

/// `Buffer.from(text, 'latin1')`: one byte per UTF-16 unit, its low byte.
fn latin1(text: &str) -> Vec<u8> {
    text.encode_utf16().map(|unit| unit as u8).collect()
}

fn write_u32_le(buf: &mut [u8], at: usize, value: u32) {
    buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u32_be(buf: &mut [u8], at: usize, value: u32) {
    buf[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn write_u16_le(buf: &mut [u8], at: usize, value: u16) {
    buf[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

/// `src.copy(dst, at)`: as many bytes as fit.
fn copy_into(dst: &mut [u8], at: usize, src: &[u8]) {
    if at >= dst.len() {
        return;
    }
    let n = src.len().min(dst.len() - at);
    dst[at..at + n].copy_from_slice(&src[..n]);
}

fn dir_record(name: &[u8], lba: u32, size: u32, dir: bool) -> Vec<u8> {
    let mut len = 33 + name.len();
    if len % 2 != 0 {
        len += 1;
    }
    let mut r = vec![0u8; len];
    r[0] = len as u8;
    write_u32_le(&mut r, 2, lba);
    write_u32_be(&mut r, 6, lba);
    write_u32_le(&mut r, 10, size);
    write_u32_be(&mut r, 14, size);
    r[25] = if dir { 2 } else { 0 };
    r[32] = name.len() as u8;
    r[33..33 + name.len()].copy_from_slice(name);
    r
}

/// An ISO 9660 image (2048-byte sectors) holding `files`, by path ('SYSTEM.CNF', 'PSP_GAME/PARAM.SFO'; one folder
/// level at most). `sectors`: the image's length (default 64).
///
/// PORT-NOTE: the TS took a `Record<string, Buffer | string>`; here every content of one call has one type (`&str`,
/// `String`, `Vec<u8>`, `&[u8]`). A text's bytes are its UTF-8 ones (TS: latin1), the same for ASCII.
pub fn synthetic_iso<D: AsRef<[u8]>>(files: &[(&str, D)], sectors: Option<usize>) -> Vec<u8> {
    let sectors = sectors.unwrap_or(64);
    let mut img = vec![0u8; sectors * SECTOR];
    let mut next: usize = 18;
    let mut alloc = |bytes: usize| -> usize {
        let at = next;
        next += bytes.div_ceil(SECTOR).max(1);
        at
    };
    let root_lba = alloc(SECTOR);
    // Folders in the order they first appear, as the TS Map: name, lba, records.
    let mut folders: Vec<(String, usize, Vec<Vec<u8>>)> = Vec::new();
    let mut root: Vec<Vec<u8>> = vec![
        dir_record(&[0], root_lba as u32, SECTOR as u32, true),
        dir_record(&[1], root_lba as u32, SECTOR as u32, true),
    ];
    for (path, content) in files {
        let data: &[u8] = content.as_ref();
        let parts: Vec<&str> = path.split('/').collect();
        let last = parts[parts.len() - 1];
        let mut folder_index: Option<usize> = None;
        if parts.len() == 2 {
            let found = folders.iter().position(|(name, _, _)| name == parts[0]);
            folder_index = Some(match found {
                Some(index) => index,
                None => {
                    let lba = alloc(SECTOR);
                    folders.push((
                        parts[0].to_string(),
                        lba,
                        vec![
                            dir_record(&[0], lba as u32, SECTOR as u32, true),
                            dir_record(&[1], root_lba as u32, SECTOR as u32, true),
                        ],
                    ));
                    root.push(dir_record(
                        &latin1(parts[0]),
                        lba as u32,
                        SECTOR as u32,
                        true,
                    ));
                    folders.len() - 1
                }
            });
        }
        let lba = alloc(data.len());
        copy_into(&mut img, lba * SECTOR, data);
        let record = dir_record(
            &latin1(&format!("{last};1")),
            lba as u32,
            data.len() as u32,
            false,
        );
        match folder_index {
            Some(index) => folders[index].2.push(record),
            None => root.push(record),
        }
    }
    copy_into(&mut img, root_lba * SECTOR, &root.concat());
    for (_, lba, records) in &folders {
        copy_into(&mut img, lba * SECTOR, &records.concat());
    }
    let pvd = 16 * SECTOR;
    img[pvd] = 1;
    copy_into(&mut img, pvd + 1, b"CD001");
    img[pvd + 6] = 1;
    copy_into(
        &mut img,
        pvd + 156,
        &dir_record(&[0], root_lba as u32, SECTOR as u32, true),
    );
    let end = 17 * SECTOR;
    img[end] = 255;
    copy_into(&mut img, end + 1, b"CD001");
    img[end + 6] = 1;
    img
}

/// The same image as raw CD frames: 2352 bytes each (sync, header, Mode 2 Form 1 user data at 24), or Mode 1 (16).
/// `mode`: 1 or 2 (default 2); `frame`: default 2352.
pub fn raw_cd_image(iso: &[u8], mode: Option<u8>, frame: Option<usize>) -> Vec<u8> {
    let mode = mode.unwrap_or(2);
    let frame = frame.unwrap_or(2352);
    let count = iso.len() / SECTOR;
    let mut out = vec![0u8; count * frame];
    for i in 0..count {
        let f = &mut out[i * frame..(i + 1) * frame];
        f[1..11].fill(255);
        f[15] = mode;
        let at = if mode == 2 { 24 } else { 16 };
        f[at..at + SECTOR].copy_from_slice(&iso[i * SECTOR..(i + 1) * SECTOR]);
    }
    out
}

/// A PARAM.SFO with these text values (PSP / PS3 game info).
pub fn synthetic_sfo(values: &[(&str, &str)]) -> Vec<u8> {
    let key_table = 20 + values.len() * 16;
    let keys: Vec<u8> = values
        .iter()
        .flat_map(|(k, _)| latin1(&format!("{k}\0")))
        .collect();
    let data_table = key_table + keys.len() + ((4 - ((key_table + keys.len()) % 4)) % 4);
    let datas: Vec<Vec<u8>> = values
        .iter()
        .map(|(_, v)| {
            let raw = latin1(&format!("{v}\0"));
            let mut padded = vec![0u8; raw.len().div_ceil(4) * 4];
            padded[..raw.len()].copy_from_slice(&raw);
            padded
        })
        .collect();
    let mut out = vec![0u8; data_table + datas.iter().map(Vec::len).sum::<usize>()];
    write_u32_be(&mut out, 0, 0x0050_5346);
    write_u32_le(&mut out, 4, 0x101);
    write_u32_le(&mut out, 8, key_table as u32);
    write_u32_le(&mut out, 12, data_table as u32);
    write_u32_le(&mut out, 16, values.len() as u32);
    let mut key_at: usize = 0;
    let mut data_at: usize = 0;
    for (i, (k, v)) in values.iter().enumerate() {
        let at = 20 + i * 16;
        write_u16_le(&mut out, at, key_at as u16);
        write_u16_le(&mut out, at + 2, 0x0204);
        write_u32_le(&mut out, at + 4, (latin1(v).len() + 1) as u32);
        write_u32_le(&mut out, at + 8, datas[i].len() as u32);
        write_u32_le(&mut out, at + 12, data_at as u32);
        key_at += k.encode_utf16().count() + 1;
        copy_into(&mut out, data_table + data_at, &datas[i]);
        data_at += datas[i].len();
    }
    copy_into(&mut out, key_table, &keys);
    out
}

/// A GameCube (or Wii, `wii`: default false) disc header with this GameID.
pub fn game_cube_header(id: &str, wii: Option<bool>) -> Vec<u8> {
    let mut head = vec![0u8; 0x440];
    copy_into(&mut head, 0, &latin1(id));
    if wii.unwrap_or(false) {
        write_u32_be(&mut head, 0x18, 0x5d1c_9ea3);
    } else {
        write_u32_be(&mut head, 0x1c, 0xc233_9f3d);
    }
    head
}
