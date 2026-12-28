//! The embedded icons, and just enough ICO parsing to turn them into pixels.

pub const LOGO: &[u8] = include_bytes!("../../assets/logo.ico");
#[cfg(any(windows, test))]
pub const EDIT_CONFIG: &[u8] = include_bytes!("../../assets/menu-items/edit-config.ico");
#[cfg(any(windows, test))]
pub const REFRESH_SESSIONS: &[u8] = include_bytes!("../../assets/menu-items/refresh-sessions.ico");

pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Every 32-bit uncompressed image in an ICO file. Anything else in it is skipped.
pub fn decode_ico(ico: &[u8]) -> Vec<Image> {
    let count = ico
        .get(4..6)
        .map_or(0, |n| usize::from(n[0]) + usize::from(n[1]) * 256);
    // A 6 byte header, then 16 bytes per image that end with the offset of its data.
    (0..count)
        .filter_map(|i| decode_bitmap(ico.get(u32_at(ico, 6 + 16 * i + 12)? as usize..)?))
        .collect()
}

fn decode_bitmap(dib: &[u8]) -> Option<Image> {
    const HEADER_SIZE: u32 = 40;
    let width = u32_at(dib, 4)?;
    // The height counts the 1-bit mask that follows the pixels as well.
    let height = u32_at(dib, 8)? / 2;
    let bits_per_pixel = u32_at(dib, 12)? >> 16;
    let compression = u32_at(dib, 16)?;
    if u32_at(dib, 0)? != HEADER_SIZE
        || bits_per_pixel != 32
        || compression != 0
        || !(1..=256).contains(&width)
        || !(1..=256).contains(&height)
    {
        return None;
    }

    let row_len = width as usize * 4;
    let pixels = dib
        .get(HEADER_SIZE as usize..)?
        .get(..row_len * height as usize)?;
    // Rows are stored bottom to top, pixels as BGRA.
    let mut rgba: Vec<u8> = pixels
        .chunks_exact(row_len)
        .rev()
        .flatten()
        .copied()
        .collect();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Image {
        width,
        height,
        rgba,
    })
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..)?
        .first_chunk()
        .map(|b| u32::from_le_bytes(*b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_embedded_icons() {
        let sizes = |ico| {
            decode_ico(ico)
                .iter()
                .map(|i| (i.width, i.height))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            sizes(LOGO),
            [
                (256, 256),
                (16, 16),
                (48, 48),
                (32, 32),
                (128, 128),
                (64, 64)
            ]
        );
        assert_eq!(sizes(EDIT_CONFIG), [(30, 31)]);
        assert_eq!(sizes(REFRESH_SESSIONS), [(32, 32)]);

        for image in [LOGO, EDIT_CONFIG, REFRESH_SESSIONS]
            .into_iter()
            .flat_map(decode_ico)
        {
            assert_eq!(image.rgba.len() as u32, image.width * image.height * 4);
            assert!(
                image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 0),
                "no transparent pixel"
            );
            assert!(
                image.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 255),
                "no opaque pixel"
            );
        }
    }

    #[test]
    fn flips_rows_and_reorders_channels() {
        let mut ico = vec![0, 0, 1, 0, 1, 0];
        ico.extend([0; 12]);
        ico.extend(22u32.to_le_bytes());
        for v in [40u32, 1, 4, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            ico.extend(v.to_le_bytes());
        }
        ico.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        let images = decode_ico(&ico);
        assert_eq!((images[0].width, images[0].height), (1, 2));
        assert_eq!(images[0].rgba, [7, 6, 5, 8, 3, 2, 1, 4]);
    }

    #[test]
    fn survives_damaged_files() {
        for len in 0..200 {
            decode_ico(&LOGO[..len]);
        }
        assert!(decode_ico(&[0xff; 4096]).is_empty());
    }
}
