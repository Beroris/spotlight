//! Mixes kept for later. A mix is gone once its lists change, so one worth having again can be
//! saved: its lists, in their order, under a name. Home shows the saved ones in a row, and
//! each plays as a list dealt anew from its lists every time it's opened.

use crate::config;
use crate::mix::MixSource;
use crate::models::FullTrack;
use anyhow::Result;
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// What a saved mix's link starts with. The rest tells one from another.
pub const SAVED_MIX_PREFIX: &str = "spotlight:saved-mix:";
/// Home's row of them.
pub const ROW_TITLE: &str = "Saved mixes";
/// The side of a saved mix's picture, in pixels.
pub const ART_SIZE: u32 = 480;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedSource {
    pub key: String,
    pub title: String,
    pub songs: Vec<FullTrack>,
    /// Where the list's picture is: an artist's photo or a playlist's cover.
    #[serde(default)]
    pub picture: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedMix {
    pub uri: String,
    pub name: String,
    pub sources: Vec<SavedSource>,
}

impl SavedMix {
    pub fn as_mix(&self) -> Vec<MixSource> {
        self.sources.iter().map(|source| MixSource { key: source.key.clone(), title: source.title.clone(), songs: source.songs.clone() }).collect()
    }

    /// Whether this holds the same lists in the same order.
    pub fn same_lists(&self, keys: &[&str]) -> bool {
        self.sources.len() == keys.len() && self.sources.iter().zip(keys).all(|(source, key)| source.key == *key)
    }

    /// Where its picture is kept, whether or not it has been made yet.
    pub fn art_path(&self) -> Result<PathBuf> {
        let id: String = self.uri.trim_start_matches(SAVED_MIX_PREFIX).chars().filter(char::is_ascii_alphanumeric).collect();
        Ok(config::config_dir()?.join("saved-mixes").join(format!("{id}.png")))
    }
}

/// A name from the lists' own: "NF + Adele", "NF + Adele + Gym", "NF + Adele and 2 more".
pub fn name_for(titles: &[&str]) -> String {
    match titles {
        [] => "Mix".to_string(),
        [one] => one.to_string(),
        [first, second] => format!("{first} + {second}"),
        [first, second, third] => format!("{first} + {second} + {third}"),
        [first, second, rest @ ..] => format!("{first} + {second} and {} more", rest.len()),
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    mixes: Vec<SavedMix>,
}

fn path() -> Result<PathBuf> {
    Ok(config::config_dir()?.join("saved-mixes.json"))
}

/// The file is there but couldn't be opened, so what is in it isn't known and mustn't be written
/// over.
static UNREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A missing file is no saved mixes, and so is a damaged one, which is set aside.
pub fn load() -> Vec<SavedMix> {
    let Ok(path) = path() else { return Vec::new() };
    let (mixes, unread) = read(&path);
    UNREAD.store(unread, std::sync::atomic::Ordering::Relaxed);
    mixes
}

/// The mixes in a file, and whether it is there but couldn't be opened.
fn read(path: &std::path::Path) -> (Vec<SavedMix>, bool) {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => return (Vec::new(), error.kind() != std::io::ErrorKind::NotFound),
    };
    match serde_json::from_slice::<File>(&bytes) {
        Ok(file) => (file.mixes, false),
        Err(_) => (Vec::new(), fs::rename(path, path.with_extension("json.damaged")).is_err()),
    }
}

pub fn save(mixes: &[SavedMix]) -> Result<()> {
    if UNREAD.load(std::sync::atomic::Ordering::Relaxed) {
        anyhow::bail!("the saved mixes couldn't be read when Spotlight opened, so they are left as they are");
    }
    let path = path()?;
    let partial = path.with_extension("json.partial");
    config::write_durably(&partial, &serde_json::to_vec(&File { mixes: mixes.to_vec() })?)?;
    fs::rename(&partial, path)?;
    Ok(())
}

/// A saved mix's picture: its first three lists' pictures as circles set in a triangle, one
/// on top and two below, meeting a little in the middle. Two lists sit side by side, and one
/// has the middle to itself. Each circle is cut clear of the one before it by a thin gap, so
/// the three read as three. The rest of the square is see-through.
pub fn triangle(pictures: &[RgbaImage], size: u32) -> RgbaImage {
    let side = size as f32;
    let (radius, centres): (f32, Vec<(f32, f32)>) = match pictures.len().min(3) {
        0 => return RgbaImage::new(size, size),
        1 => (0.46 * side, vec![(0.5, 0.5)]),
        2 => (0.3 * side, vec![(0.32, 0.5), (0.68, 0.5)]),
        // The corners of a triangle around the middle, lifted a touch so the three sit level
        // in the square.
        _ => (0.275 * side, vec![(0.5, 0.315), (0.286, 0.685), (0.714, 0.685)]),
    };
    let gap = (side / 60.0).max(2.0);
    let mut art = RgbaImage::new(size, size);
    for (picture, (centre_x, centre_y)) in pictures.iter().zip(centres) {
        let (centre_x, centre_y) = (centre_x * side, centre_y * side);
        // The picture, cut square from its middle and sized to the circle.
        let short = picture.width().min(picture.height()).max(1);
        let square = image::imageops::crop_imm(picture, (picture.width() - short) / 2, (picture.height() - short) / 2, short, short).to_image();
        let across = (radius * 2.0).ceil() as u32;
        let face = image::imageops::resize(&square, across, across, image::imageops::FilterType::Triangle);
        for y in 0..size {
            for x in 0..size {
                let away = ((x as f32 + 0.5 - centre_x).powi(2) + (y as f32 + 0.5 - centre_y).powi(2)).sqrt();
                // Clears the gap around this circle out of what's under it, with soft edges.
                let cleared = (radius + gap + 0.5 - away).clamp(0.0, 1.0);
                let inside = (radius + 0.5 - away).clamp(0.0, 1.0);
                if cleared <= 0.0 {
                    continue;
                }
                let pixel = art.get_pixel_mut(x, y);
                for part in pixel.0.iter_mut() {
                    *part = (*part as f32 * (1.0 - cleared)).round() as u8;
                }
                if inside <= 0.0 {
                    continue;
                }
                let from_x = ((x as f32 + 0.5 - (centre_x - radius)).floor() as i64).clamp(0, across as i64 - 1) as u32;
                let from_y = ((y as f32 + 0.5 - (centre_y - radius)).floor() as i64).clamp(0, across as i64 - 1) as u32;
                let colour = face.get_pixel(from_x, from_y);
                // Kept with its opacity multiplied in while it's built, and undone at the end.
                let alpha = inside * colour.0[3] as f32 / 255.0;
                for part in 0..3 {
                    pixel.0[part] = (pixel.0[part] as f32 + colour.0[part] as f32 * alpha).round().min(255.0) as u8;
                }
                pixel.0[3] = (pixel.0[3] as f32 + 255.0 * alpha).round().min(255.0) as u8;
            }
        }
    }
    for pixel in art.pixels_mut() {
        let alpha = pixel.0[3] as f32;
        if alpha > 0.0 {
            for part in 0..3 {
                pixel.0[part] = (pixel.0[part] as f32 * 255.0 / alpha).round().min(255.0) as u8;
            }
        }
    }
    art
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn plain(colour: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(64, 64, Rgba(colour))
    }

    #[test]
    fn names_come_from_the_lists() {
        assert_eq!(name_for(&["NF", "Adele"]), "NF + Adele");
        assert_eq!(name_for(&["NF", "Adele", "Gym"]), "NF + Adele + Gym");
        assert_eq!(name_for(&["NF", "Adele", "Gym", "Sleep"]), "NF + Adele and 2 more");
    }

    #[test]
    fn three_pictures_make_a_triangle_of_circles() {
        let art = triangle(&[plain([255, 0, 0, 255]), plain([0, 255, 0, 255]), plain([0, 0, 255, 255])], 240);
        let at = |x: f32, y: f32| art.get_pixel((x * 240.0) as u32, (y * 240.0) as u32).0;
        assert_eq!(at(0.5, 0.2), [255, 0, 0, 255], "the first on top");
        assert_eq!(at(0.2, 0.7), [0, 255, 0, 255], "the second at the bottom left");
        assert_eq!(at(0.8, 0.7), [0, 0, 255, 255], "the third at the bottom right");
        assert_eq!(at(0.02, 0.02)[3], 0, "the corners are see-through");
        assert_eq!(at(0.98, 0.98)[3], 0);
        // Where they meet in the middle, the last one drawn is on top.
        assert_eq!(at(0.56, 0.52), [0, 0, 255, 255]);
    }

    #[test]
    fn fewer_pictures_still_fill_the_square() {
        let two = triangle(&[plain([255, 0, 0, 255]), plain([0, 255, 0, 255])], 120);
        assert_eq!(two.get_pixel(24, 60).0, [255, 0, 0, 255]);
        assert_eq!(two.get_pixel(96, 60).0, [0, 255, 0, 255]);
        let one = triangle(&[plain([9, 9, 9, 255])], 120);
        assert_eq!(one.get_pixel(60, 60).0, [9, 9, 9, 255]);
        assert_eq!(triangle(&[], 120).get_pixel(60, 60).0[3], 0);
    }

    #[test]
    fn a_saved_mix_knows_its_own_lists() {
        let source = |key: &str| SavedSource { key: key.into(), title: key.into(), songs: Vec::new(), picture: None };
        let mix = SavedMix { uri: format!("{SAVED_MIX_PREFIX}1"), name: "A + B".into(), sources: vec![source("a"), source("b")] };
        assert!(mix.same_lists(&["a", "b"]));
        assert!(!mix.same_lists(&["b", "a"]), "another order is another mix: the order sets the shares");
        assert!(!mix.same_lists(&["a"]));
        assert_eq!(mix.as_mix().len(), 2);
    }
}
