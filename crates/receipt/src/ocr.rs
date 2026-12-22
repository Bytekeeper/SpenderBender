//! Text recognition with the PaddleOCR PP-OCRv6 models, run by tract.
//! The pre- and post-processing must match what the models were trained with.

use anyhow::{Context, Result};
use image::imageops::{self, FilterType};
use image::{GrayImage, Luma, Rgb, RgbImage};
use imageproc::contrast::otsu_level;
use imageproc::geometric_transformations::{Border, Interpolation, Projection, warp_into};
use imageproc::geometry::min_area_rect;
use imageproc::point::Point;
use imageproc::region_labelling::{Connectivity, connected_components};
use std::collections::HashMap;
use std::path::Path;
use tract_onnx::prelude::*;

pub const DET_MODEL: &str = "pp-ocrv6_small_det.onnx";
pub const REC_MODEL: &str = "pp-ocrv6_small_rec.onnx";
pub const DICT: &str = "ppocrv6_dict.txt";

/// tract can't resolve symbolic sizes in the detection model, so its input is always this square.
const DET_SIZE: usize = 960;
/// A faint minus often loses to the blank, but keeps a clearly higher chance than on other words.
const MINUS_CHANCE: f32 = 0.05;
/// A digit the model gave at least this chance in place of the one it read, e.g. "9" for "3".
const DIGIT_CHANCE: f32 = 0.05;
const REC_HEIGHT: usize = 48;
/// Letters at least this high, measured in the height of a normal text box, are double-height
/// print. Measured on real receipts: 0.92 and more in such print, up to 0.74 in other text.
const TALL_LETTER: f32 = 0.85;
const REC_MIN_WIDTH: usize = 320;

pub struct Ocr {
    det: Model,
    rec: Model,
    /// Index 0 is the CTC "blank", the last entry is the space.
    chars: Vec<char>,
    minus: usize,
}

pub struct Reading {
    pub text: String,
    /// The text again, each time with one change the model saw some chance for: a minus
    /// added to a word, or one digit replaced by another.
    pub alternatives: Vec<String>,
}

type Model = Arc<TypedRunnableModel>;
type Corners = [(f32, f32); 4];

impl Ocr {
    /// Loads the model files from `dir`.
    pub fn load(dir: &Path) -> Result<Self> {
        let onnx = tract_onnx::onnx()
            .with_ignore_output_shapes(true)
            .with_ignore_value_info(true);
        let det = onnx
            .model_for_path(dir.join(DET_MODEL))
            .with_context(|| format!("Loading {DET_MODEL} from {}", dir.display()))?
            .with_input_fact(0, f32::fact([1, 3, DET_SIZE, DET_SIZE]).into())?
            .into_optimized()?
            .into_runnable()?;
        let rec = onnx
            .model_for_path(dir.join(REC_MODEL))
            .with_context(|| format!("Loading {REC_MODEL} from {}", dir.display()))?;
        let width = rec.sym("W");
        let rec = rec
            .with_input_fact(
                0,
                f32::fact([1.to_dim(), 3.to_dim(), REC_HEIGHT.to_dim(), width.to_dim()]).into(),
            )?
            .into_optimized()?
            .into_runnable()?;
        let dict = std::fs::read_to_string(dir.join(DICT))
            .with_context(|| format!("Loading {DICT} from {}", dir.display()))?;
        let mut chars = vec!['\0'];
        chars.extend(dict.lines().map(|line| line.chars().next().unwrap_or(' ')));
        chars.push(' ');
        let minus = chars
            .iter()
            .position(|&c| c == '-')
            .context("No minus in the dictionary")?;
        Ok(Self {
            det,
            rec,
            chars,
            minus,
        })
    }

    /// Returns the text of the image line by line.
    pub fn read(&self, img: &RgbImage) -> Result<Reading> {
        // Straighten the photo first, so text lines are horizontal and plain rectangles fit them.
        // Cropping to the text matters as much: detection sees the image scaled to 960 pixels.
        let mut boxes = self.detect(img)?;
        let mut angle = text_angle(&boxes);
        // The detector is trained on horizontal text; a lossless quarter turn makes it so.
        let turned;
        let img = if angle.abs() > 45_f32.to_radians() {
            turned = imageops::rotate90(img);
            boxes = self.detect(&turned)?;
            angle = text_angle(&boxes);
            &turned
        } else {
            img
        };
        if boxes.is_empty() {
            return Ok(Reading {
                text: String::new(),
                alternatives: Vec::new(),
            });
        }
        // Text around the receipt, e.g. on a keyboard, would widen the crop: the receipt then
        // gets few pixels, and each strip in detect_in_strips covers too much of its length.
        let boxes = receipt_column(boxes, -angle);
        let angle = text_angle(&boxes);
        let straight = straighten_and_crop(img, &boxes, -angle);
        let (regions, tilts): (Vec<_>, Vec<f32>) = self
            .detect_in_strips(&straight)?
            .iter()
            .map(|(corners, tilt)| (bounds(corners, straight.width(), straight.height()), *tilt))
            .filter(|((x0, y0, x1, y1), _)| x1 > x0 && y1 > y0)
            .unzip();
        let (regions, tilts) = split_stacked_lines(&straight, regions, tilts);
        let (regions, tilts) = join_split_prices(regions, tilts, straight.width());
        let line = median_height(&regions);
        // Recognition takes most of the time, and the text boxes are independent.
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let chunk_size = regions.len().div_ceil(threads).max(1);
        let texts: Vec<(String, Vec<String>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = regions
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(|| {
                        chunk
                            .iter()
                            .map(|&(x0, y0, x1, y1)| {
                                let crop = imageops::crop_imm(&straight, x0, y0, x1 - x0, y1 - y0)
                                    .to_image();
                                // Double-height letters are no wider than others. Scaled to
                                // the model's height they get so narrow that it skips some.
                                let stretch = if is_double_height(&crop, line) {
                                    2.0
                                } else {
                                    1.0
                                };
                                self.recognize(&crop, stretch)
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("recognition thread panicked"))
                .collect::<Result<Vec<_>>>()
        })?
        .into_iter()
        .flatten()
        .collect();
        let middle = straight.width() as f32 / 2.0;
        let words: Vec<Word> = regions
            .iter()
            .zip(tilts)
            .zip(texts)
            .filter(|(_, (text, _))| !text.trim().is_empty())
            .map(|((&(x0, y0, x1, y1), tilt), (text, alternatives))| Word {
                // Measured along the strip's own text direction, so the words of a line match.
                y_center: (y0 + y1) as f32 / 2.0 - tilt.tan() * ((x0 + x1) as f32 / 2.0 - middle),
                height: (y1 - y0) as f32,
                x: x0 as f32,
                text: text.trim().to_string(),
                alternatives: alternatives.iter().map(|t| t.trim().to_string()).collect(),
            })
            .collect();
        let alternatives = (0..words.len())
            .flat_map(|i| (0..words[i].alternatives.len()).map(move |a| (i, a)))
            .map(|(i, a)| {
                let mut changed = words.clone();
                changed[i].text = words[i].alternatives[a].clone();
                join_lines(changed)
            })
            .collect();
        Ok(Reading {
            text: join_lines(words),
            alternatives,
        })
    }

    /// Detection sees the image scaled down to DET_SIZE, which merges the lines of a long
    /// receipt. So a tall image is read in overlapping, roughly square strips. Each box comes
    /// with its strip's text angle, as a crumpled receipt is tilted differently along its length.
    fn detect_in_strips(&self, img: &RgbImage) -> Result<Vec<(Corners, f32)>> {
        let (w, h) = img.dimensions();
        let strip = w.max(DET_SIZE as u32);
        if h <= strip * 3 / 2 {
            let boxes = self.detect(img)?;
            let tilt = text_angle(&boxes);
            return Ok(boxes.into_iter().map(|b| (b, tilt)).collect());
        }
        // Wider than any text line is tall, so every line lies whole in one strip.
        let overlap = strip / 4;
        let mut boxes = Vec::new();
        let mut top = 0;
        loop {
            let height = strip.min(h - top);
            let last = top + height == h;
            // Each strip keeps the boxes centered in its part of the overlaps.
            let keep_from = if top == 0 {
                0.0
            } else {
                (top + overlap / 2) as f32
            };
            let keep_to = if last {
                f32::MAX
            } else {
                (top + height - overlap / 2) as f32
            };
            let part = imageops::crop_imm(img, 0, top, w, height).to_image();
            let found = self.detect(&part)?;
            let tilt = text_angle(&found);
            for corners in found {
                let corners = corners.map(|(x, y)| (x, y + top as f32));
                let center = corners.iter().map(|p| p.1).sum::<f32>() / 4.0;
                if (keep_from..keep_to).contains(&center) {
                    boxes.push((corners, tilt));
                }
            }
            if last {
                return Ok(boxes);
            }
            top += strip - overlap;
        }
    }

    /// DB text detection: the model gives a "text here" probability per pixel; each connected
    /// region above the threshold becomes one text box.
    fn detect(&self, img: &RgbImage) -> Result<Vec<Corners>> {
        let scale = DET_SIZE as f32 / img.width().max(img.height()) as f32;
        let w = ((img.width() as f32 * scale) as u32).clamp(1, DET_SIZE as u32);
        let h = ((img.height() as f32 * scale) as u32).clamp(1, DET_SIZE as u32);
        let small = imageops::resize(img, w, h, FilterType::Triangle);
        // ImageNet mean/std, but in BGR channel order, as PaddleOCR trains with OpenCV images.
        let mean = [0.485, 0.456, 0.406];
        let std = [0.229, 0.224, 0.225];
        let input =
            tract_ndarray::Array4::from_shape_fn((1, 3, DET_SIZE, DET_SIZE), |(_, c, y, x)| {
                if x as u32 >= w || y as u32 >= h {
                    return 0.0;
                }
                let v = small.get_pixel(x as u32, y as u32)[2 - c] as f32 / 255.0;
                (v - mean[c]) / std[c]
            });
        let output = self.det.run(tvec!(input.into_tensor().into()))?;
        let prob = output[0].to_plain_array_view::<f32>()?;

        let bitmap = GrayImage::from_fn(w, h, |x, y| {
            Luma([(prob[[0, 0, y as usize, x as usize]] > 0.3) as u8])
        });
        let labels = connected_components(&bitmap, Connectivity::Eight, Luma([0]));
        let count = labels.pixels().map(|l| l[0]).max().unwrap_or(0) as usize;
        let mut regions: Vec<(Vec<Point<i32>>, f32)> = vec![(Vec::new(), 0.0); count + 1];
        for (x, y, label) in labels.enumerate_pixels() {
            if label[0] > 0 {
                let region = &mut regions[label[0] as usize];
                region.0.push(Point::new(x as i32, y as i32));
                region.1 += prob[[0, 0, y as usize, x as usize]];
            }
        }

        let mut boxes = Vec::new();
        for (points, prob_sum) in regions.iter().skip(1) {
            if points.len() < 4 || prob_sum / (points.len() as f32) < 0.6 {
                continue;
            }
            let rect = min_area_rect(points).map(|p| (p.x as f32 + 0.5, p.y as f32 + 0.5));
            let center = (
                rect.iter().map(|p| p.0).sum::<f32>() / 4.0,
                rect.iter().map(|p| p.1).sum::<f32>() / 4.0,
            );
            let e1 = (rect[1].0 - rect[0].0, rect[1].1 - rect[0].1);
            let e2 = (rect[2].0 - rect[1].0, rect[2].1 - rect[1].1);
            // Pixel indices, so the real extent is one pixel larger.
            let (l1, l2) = (e1.0.hypot(e1.1) + 1.0, e2.0.hypot(e2.1) + 1.0);
            if l1.min(l2) < 3.0 {
                continue;
            }
            let u1 = if l1 > 1.0 {
                (e1.0 / (l1 - 1.0), e1.1 / (l1 - 1.0))
            } else {
                (1.0, 0.0)
            };
            let u2 = (-u1.1, u1.0);
            // The model predicts shrunken text regions; PaddleOCR grows them back by this distance.
            let d = l1 * l2 * 1.5 / (2.0 * (l1 + l2));
            let (a, b) = (l1 / 2.0 + d, l2 / 2.0 + d);
            let corner = |s1: f32, s2: f32| {
                (
                    (center.0 + s1 * a * u1.0 + s2 * b * u2.0) / scale,
                    (center.1 + s1 * a * u1.1 + s2 * b * u2.1) / scale,
                )
            };
            boxes.push([
                corner(-1.0, -1.0),
                corner(1.0, -1.0),
                corner(1.0, 1.0),
                corner(-1.0, 1.0),
            ]);
        }
        Ok(boxes)
    }

    /// CRNN recognition with greedy CTC decoding. Also returns alternative texts: with a minus
    /// added where the model gave one at least MINUS_CHANCE, if the text has none, and with
    /// one digit replaced where the model gave another digit at least DIGIT_CHANCE.
    /// `stretch` widens the crop.
    fn recognize(&self, crop: &RgbImage, stretch: f32) -> Result<(String, Vec<String>)> {
        let aspect = stretch * crop.width() as f32 / crop.height() as f32;
        let w = ((REC_HEIGHT as f32 * aspect).ceil() as u32).max(1);
        let resized = imageops::resize(crop, w, REC_HEIGHT as u32, FilterType::Triangle);
        let width = (w as usize).max(REC_MIN_WIDTH);
        let input =
            tract_ndarray::Array4::from_shape_fn((1, 3, REC_HEIGHT, width), |(_, c, y, x)| {
                if x as u32 >= w {
                    return 0.0;
                }
                resized.get_pixel(x as u32, y as u32)[2 - c] as f32 / 127.5 - 1.0
            });
        let output = self.rec.run(tvec!(input.into_tensor().into()))?;
        let scores = output[0].to_plain_array_view::<f32>()?;
        let mut text = String::new();
        let mut previous = 0;
        // Chance of the minus and the character count before it.
        let mut minus = (0.0, 0);
        // Per character of the text: the likeliest other digit and its chance.
        let mut other_digit: Vec<(f32, char)> = Vec::new();
        for step in scores.index_axis(tract_ndarray::Axis(0), 0).outer_iter() {
            let best = step
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .map_or(0, |(i, _)| i);
            if best != self.minus && step[self.minus] > minus.0 {
                minus = (step[self.minus], text.chars().count());
            }
            if best != previous && best != 0 {
                text.push(self.chars.get(best).copied().unwrap_or('?'));
                other_digit.push((0.0, ' '));
            }
            let read = self.chars.get(best).copied().unwrap_or('?');
            if best != 0 && read.is_ascii_digit() {
                // A character spans several steps; its alternative is the best over all of them.
                let alternative = step
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i != best)
                    .filter_map(|(i, &chance)| Some((chance, *self.chars.get(i)?)))
                    .filter(|(_, c)| c.is_ascii_digit())
                    .max_by(|a, b| a.0.total_cmp(&b.0));
                if let (Some(alternative), Some(last)) = (alternative, other_digit.last_mut())
                    && alternative.0 > last.0
                {
                    *last = alternative;
                }
            }
            previous = best;
        }
        let mut alternatives = Vec::new();
        if minus.0 >= MINUS_CHANCE && !text.contains('-') {
            let mut changed: String = text.chars().take(minus.1).collect();
            changed.push('-');
            changed.extend(text.chars().skip(minus.1));
            alternatives.push(changed);
        }
        for (position, &(chance, digit)) in other_digit.iter().enumerate() {
            if chance >= DIGIT_CHANCE {
                let mut chars: Vec<char> = text.chars().collect();
                chars[position] = digit;
                alternatives.push(chars.into_iter().collect());
            }
        }
        Ok((text, alternatives))
    }
}

/// Main text direction in radians, in (-90°, 90°].
fn text_angle(boxes: &[Corners]) -> f32 {
    // Average of doubled angles, because a line at +89° and one at -89° point the same way.
    // Long, thin boxes count more; nearly square ones (single letters) have no clear direction.
    let (mut sx, mut sy) = (0.0, 0.0);
    for b in boxes {
        let e1 = (b[1].0 - b[0].0, b[1].1 - b[0].1);
        let e2 = (b[2].0 - b[1].0, b[2].1 - b[1].1);
        let (l1, l2) = (e1.0.hypot(e1.1), e2.0.hypot(e2.1));
        let (edge, weight) = if l1 >= l2 {
            (e1, l1 - l2)
        } else {
            (e2, l2 - l1)
        };
        let a = 2.0 * edge.1.atan2(edge.0);
        sx += weight * a.cos();
        sy += weight * a.sin();
    }
    sy.atan2(sx) / 2.0
}

/// A text box as left, top, right and bottom edge.
type Region = (u32, u32, u32, u32);

/// The height of a normal line; 0 without any.
fn median_height(regions: &[Region]) -> u32 {
    let mut heights: Vec<u32> = regions.iter().map(|r| r.3 - r.1).collect();
    heights.sort();
    heights.get(heights.len() / 2).copied().unwrap_or(0)
}

/// Tells one line of double-height print from several normal lines, or a tilted one, in a tall
/// box: only its letters are tall themselves. `line` is the height of a normal text box.
fn is_double_height(crop: &RgbImage, line: u32) -> bool {
    if crop.height() * 2 < line * 3 {
        return false;
    }
    let gray = imageops::grayscale(crop);
    let paper = otsu_level(&gray);
    let ink = GrayImage::from_fn(gray.width(), gray.height(), |x, y| {
        Luma([(gray.get_pixel(x, y)[0] <= paper) as u8])
    });
    let letters = connected_components(&ink, Connectivity::Eight, Luma([0]));
    let mut extents: HashMap<u32, (u32, u32)> = HashMap::new();
    for (_, y, letter) in letters.enumerate_pixels().filter(|(_, _, l)| l[0] > 0) {
        let extent = extents.entry(letter[0]).or_insert((y, y));
        extent.1 = y;
    }
    let tall = extents
        .values()
        .filter(|(top, bottom)| (bottom - top + 1) as f32 >= TALL_LETTER * line as f32)
        .count();
    // A single one can be a shadow or the edge of the paper.
    tall >= 2
}

/// Detection merges short lines lying above each other into one tall box, e.g. a column of
/// prices at a bend of the paper. Such narrow boxes are cut into line-high slices. Wide boxes
/// are tall when a long line is tilted, and stay whole.
fn split_stacked_lines(
    img: &RgbImage,
    regions: Vec<Region>,
    tilts: Vec<f32>,
) -> (Vec<Region>, Vec<f32>) {
    let line = median_height(&regions);
    if regions.is_empty() {
        return (regions, tilts);
    }
    let mut boxes = (Vec::new(), Vec::new());
    for (r, tilt) in regions.into_iter().zip(tilts) {
        let narrow = r.2 - r.0 < 4 * line;
        let lines = ((r.3 - r.1) as f32 / line as f32).round() as u32;
        let whole = !narrow
            || is_double_height(
                &imageops::crop_imm(img, r.0, r.1, r.2 - r.0, r.3 - r.1).to_image(),
                line,
            );
        let lines = if whole { 1 } else { lines.max(1) };
        let height = (r.3 - r.1) / lines;
        for i in 0..lines {
            boxes
                .0
                .push((r.0, r.1 + i * height, r.2, r.1 + (i + 1) * height));
            boxes.1.push(tilt);
        }
    }
    boxes
}

/// Detection splits a blurry price at its comma, e.g. "0" and ",49". Two small boxes side by
/// side on one line, in the right half where prices are, are read as one. Each box joins at
/// most once, so a joined box can't grow over neighboring lines.
fn join_split_prices(regions: Vec<Region>, tilts: Vec<f32>, width: u32) -> (Vec<Region>, Vec<f32>) {
    let line = median_height(&regions);
    if regions.is_empty() {
        return (regions, tilts);
    }
    let small = |r: &Region| r.0 > width / 2 && r.2 - r.0 < 2 * line;
    let mut order: Vec<usize> = (0..regions.len()).collect();
    order.sort_by_key(|&i| regions[i].0);
    let mut used = vec![false; regions.len()];
    let mut out = (Vec::new(), Vec::new());
    for (n, &i) in order.iter().enumerate() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let a = regions[i];
        let partner = order[n + 1..].iter().copied().find(|&j| {
            let b = regions[j];
            let shared = a.3.min(b.3).saturating_sub(a.1.max(b.1));
            !used[j]
                && small(&a)
                && small(&b)
                && shared * 10 >= (a.3 - a.1).min(b.3 - b.1) * 6
                && (b.0 as i64 - a.2 as i64) < line as i64 / 2
        });
        let joined = match partner {
            Some(j) => {
                used[j] = true;
                let b = regions[j];
                (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
            }
            None => a,
        };
        out.0.push(joined);
        out.1.push(tilts[i]);
    }
    out
}

/// The boxes of the receipt: across the text direction, the stretch that many boxes cover.
/// Other text in the photo, e.g. on a keyboard beside it, covers its place with few boxes.
fn receipt_column(boxes: Vec<Corners>, angle: f32) -> Vec<Corners> {
    let (sin, cos) = angle.sin_cos();
    let spans: Vec<(f32, f32)> = boxes
        .iter()
        .map(|b| {
            b.iter()
                .map(|&(x, y)| cos * x - sin * y)
                .fold((f32::MAX, f32::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)))
        })
        .collect();
    let mut edges: Vec<f32> = spans.iter().flat_map(|&(x0, x1)| [x0, x1]).collect();
    edges.sort_by(f32::total_cmp);
    // How many boxes cover each stretch between neighboring edges.
    let counts: Vec<usize> = edges
        .windows(2)
        .map(|w| {
            let middle = (w[0] + w[1]) / 2.0;
            spans
                .iter()
                .filter(|&&(x0, x1)| x0 < middle && middle < x1)
                .count()
        })
        .collect();
    let Some((peak, &most)) = counts.iter().enumerate().max_by_key(|&(_, c)| *c) else {
        return boxes;
    };
    let enough = (most / 10).max(3).min(most);
    let (mut first, mut last) = (peak, peak);
    while first > 0 && counts[first - 1] >= enough {
        first -= 1;
    }
    while last + 1 < counts.len() && counts[last + 1] >= enough {
        last += 1;
    }
    let (from, to) = (edges[first], edges[last + 1]);
    boxes
        .into_iter()
        .zip(spans)
        .filter(|(_, (x0, x1))| *x0 < to && *x1 > from)
        .map(|(b, _)| b)
        .collect()
}

/// Rotates around the image center by `angle` and crops to the given text boxes plus a margin.
fn straighten_and_crop(img: &RgbImage, boxes: &[Corners], angle: f32) -> RgbImage {
    let (cx, cy) = (img.width() as f32 / 2.0, img.height() as f32 / 2.0);
    let (sin, cos) = angle.sin_cos();
    let rotated = boxes.iter().flatten().map(|&(x, y)| {
        (
            cos * (x - cx) - sin * (y - cy),
            sin * (x - cx) + cos * (y - cy),
        )
    });
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (x, y) in rotated {
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    let margin = (x1 - x0).max(y1 - y0) / 20.0;
    let (x0, y0) = (x0 - margin, y0 - margin);
    let (w, h) = (
        (x1 + margin - x0).ceil() as u32,
        (y1 + margin - y0).ceil() as u32,
    );
    let projection = Projection::translate(-x0, -y0)
        * Projection::rotate(angle)
        * Projection::translate(-cx, -cy);
    let mut out = RgbImage::new(w, h);
    warp_into(
        img,
        projection,
        Interpolation::Bilinear,
        Border::Constant(Rgb([0, 0, 0])),
        &mut out,
    );
    out
}

fn bounds(corners: &Corners, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let clamp_x = |v: f32| v.clamp(0.0, width as f32) as u32;
    let clamp_y = |v: f32| v.clamp(0.0, height as f32) as u32;
    let xs = corners.iter().map(|p| p.0);
    let ys = corners.iter().map(|p| p.1);
    (
        clamp_x(xs.clone().fold(f32::MAX, f32::min)),
        clamp_y(ys.clone().fold(f32::MAX, f32::min)),
        clamp_x(xs.fold(f32::MIN, f32::max).ceil()),
        clamp_y(ys.fold(f32::MIN, f32::max).ceil()),
    )
}

#[derive(Clone)]
struct Word {
    y_center: f32,
    height: f32,
    x: f32,
    text: String,
    alternatives: Vec<String>,
}

/// Words whose vertical centers are closer than half a word height belong to the same line.
fn join_lines(mut words: Vec<Word>) -> String {
    words.sort_by(|a, b| a.y_center.total_cmp(&b.y_center));
    let mut lines: Vec<Vec<Word>> = Vec::new();
    for word in words {
        match lines.last_mut() {
            Some(line)
                if (word.y_center - line[0].y_center).abs()
                    < line[0].height.min(word.height) / 2.0 =>
            {
                line.push(word)
            }
            _ => lines.push(vec![word]),
        }
    }
    let mut text = String::new();
    for mut line in lines {
        line.sort_by(|a, b| a.x.total_cmp(&b.x));
        let words: Vec<&str> = line.iter().map(|w| w.text.as_str()).collect();
        text.push_str(&words.join(" "));
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_box(angle_deg: f32, length: f32, thickness: f32) -> Corners {
        let (s, c) = angle_deg.to_radians().sin_cos();
        [
            (0.0, 0.0),
            (length * c, length * s),
            (length * c - thickness * s, length * s + thickness * c),
            (-thickness * s, thickness * c),
        ]
    }

    #[test]
    fn text_angle_ignores_edge_direction_and_letters() {
        // Lines near +-90° must average to 90°, not to 0°.
        let boxes = [
            line_box(89.0, 400.0, 40.0),
            line_box(-89.0, 400.0, 40.0),
            line_box(30.0, 42.0, 40.0),
        ];
        assert!((text_angle(&boxes).to_degrees().abs() - 90.0).abs() < 0.5);
        let tilted = [line_box(7.0, 600.0, 40.0), line_box(187.0, 300.0, 40.0)];
        assert!((text_angle(&tilted).to_degrees() - 7.0).abs() < 0.1);
    }

    #[test]
    fn joins_a_price_split_at_its_comma_once() {
        let regions = vec![
            (100, 0, 300, 40),
            (330, 0, 380, 40),
            // "0" and ",49" on the right, and a tax class right after them.
            (900, 0, 930, 40),
            (935, 2, 990, 42),
            (1000, 0, 1030, 40),
            (900, 50, 990, 90),
        ];
        let (joined, _) = join_split_prices(regions, vec![0.0; 6], 1200);
        assert_eq!(
            joined,
            [
                (100, 0, 300, 40),
                (330, 0, 380, 40),
                (900, 0, 990, 42),
                (900, 50, 990, 90),
                (1000, 0, 1030, 40)
            ]
        );
    }

    #[test]
    fn splits_narrow_boxes_over_several_lines() {
        let line = (0, 0, 300, 40);
        let double_height = (900, 200, 1000, 280);
        let regions = vec![
            line,
            line,
            line,
            line,
            (900, 0, 1000, 120),
            (0, 100, 900, 180),
            double_height,
        ];
        let mut img = RgbImage::from_pixel(1000, 300, Rgb([220; 3]));
        let mut letter = |x0: u32, y0: u32, height: u32| {
            for (x, y) in (x0..x0 + 12).flat_map(|x| (y0..y0 + height).map(move |y| (x, y))) {
                img.put_pixel(x, y, Rgb([40; 3]));
            }
        };
        for x in [910, 940, 970] {
            for y in [10, 50, 90] {
                letter(x, y, 22);
            }
            letter(x, 215, 46);
        }
        let (split, tilts) = split_stacked_lines(&img, regions, vec![0.0; 7]);
        assert_eq!(
            split[4..7],
            [
                (900, 0, 1000, 40),
                (900, 40, 1000, 80),
                (900, 80, 1000, 120)
            ]
        );
        // A long tilted line is as tall, but wide.
        assert_eq!(split[7], (0, 100, 900, 180));
        assert_eq!(split[8..], [double_height]);
        assert_eq!(tilts.len(), 9);
    }

    #[test]
    fn receipt_column_drops_text_beside_the_receipt() {
        let at = |x: f32, y: f32, w: f32| [(x, y), (x + w, y), (x + w, y + 30.0), (x, y + 30.0)];
        // Short names with prices far right of them, and lines across the receipt.
        let mut receipt = vec![at(900.0, 0.0, 800.0), at(950.0, 40.0, 700.0)];
        for line in 0..12 {
            let y = 200.0 + 40.0 * line as f32;
            receipt.push(at(900.0, y, 300.0));
            receipt.push(at(1600.0, y, 100.0));
        }
        receipt.push(at(900.0, 800.0, 800.0));
        // Keyboard labels left of the receipt, some above each other.
        let mut boxes = receipt.clone();
        boxes.extend([
            at(100.0, 300.0, 80.0),
            at(110.0, 400.0, 60.0),
            at(250.0, 500.0, 60.0),
        ]);
        assert_eq!(receipt_column(boxes, 0.0), receipt);
    }
}
