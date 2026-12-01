//! Objective quality metrics (PSNR, SSIM) for images; video metrics come from ffmpeg.

use image::DynamicImage;
use serde::Serialize;

use crate::media::MediaError;

/// Quality of a distorted image compared with a reference.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct QualityScore {
    /// Peak signal-to-noise ratio in dB over RGB (`f64::INFINITY` when identical).
    pub psnr_db: f64,
    /// Mean structural similarity of luma (8x8 windows, 1.0 = identical).
    pub ssim: f64,
}

fn luma(image: &DynamicImage) -> Vec<f64> {
    image
        .to_rgb8()
        .pixels()
        .map(|pixel| {
            0.299 * f64::from(pixel[0]) + 0.587 * f64::from(pixel[1]) + 0.114 * f64::from(pixel[2])
        })
        .collect()
}

/// PSNR over 8-bit RGB samples.
pub fn psnr(reference: &DynamicImage, distorted: &DynamicImage) -> Result<f64, MediaError> {
    check_dimensions(reference, distorted)?;
    let left = reference.to_rgb8();
    let right = distorted.to_rgb8();
    let squared: f64 = left
        .as_raw()
        .iter()
        .zip(right.as_raw())
        .map(|(a, b)| {
            let difference = f64::from(*a) - f64::from(*b);
            difference * difference
        })
        .sum();
    let mse = squared / left.as_raw().len() as f64;
    Ok(if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    })
}

/// Mean SSIM on luma with non-overlapping 8x8 windows.
pub fn ssim(reference: &DynamicImage, distorted: &DynamicImage) -> Result<f64, MediaError> {
    check_dimensions(reference, distorted)?;
    let (width, height) = (reference.width() as usize, reference.height() as usize);
    let left = luma(reference);
    let right = luma(distorted);
    let c1 = (0.01f64 * 255.0).powi(2);
    let c2 = (0.03f64 * 255.0).powi(2);
    let window = 8usize;
    let mut total = 0.0;
    let mut count = 0usize;
    let mut y = 0;
    while y < height {
        let window_height = window.min(height - y);
        let mut x = 0;
        while x < width {
            let window_width = window.min(width - x);
            let n = (window_width * window_height) as f64;
            let (mut sum_a, mut sum_b, mut sum_aa, mut sum_bb, mut sum_ab) =
                (0.0, 0.0, 0.0, 0.0, 0.0);
            for row in y..y + window_height {
                for column in x..x + window_width {
                    let a = left[row * width + column];
                    let b = right[row * width + column];
                    sum_a += a;
                    sum_b += b;
                    sum_aa += a * a;
                    sum_bb += b * b;
                    sum_ab += a * b;
                }
            }
            let mean_a = sum_a / n;
            let mean_b = sum_b / n;
            let variance_a = (sum_aa / n - mean_a * mean_a).max(0.0);
            let variance_b = (sum_bb / n - mean_b * mean_b).max(0.0);
            let covariance = sum_ab / n - mean_a * mean_b;
            total += ((2.0 * mean_a * mean_b + c1) * (2.0 * covariance + c2))
                / ((mean_a * mean_a + mean_b * mean_b + c1) * (variance_a + variance_b + c2));
            count += 1;
            x += window;
        }
        y += window;
    }
    Ok(if count == 0 {
        1.0
    } else {
        total / count as f64
    })
}

/// PSNR and SSIM together.
pub fn compare(
    reference: &DynamicImage,
    distorted: &DynamicImage,
) -> Result<QualityScore, MediaError> {
    Ok(QualityScore {
        psnr_db: psnr(reference, distorted)?,
        ssim: ssim(reference, distorted)?,
    })
}

fn check_dimensions(reference: &DynamicImage, distorted: &DynamicImage) -> Result<(), MediaError> {
    if reference.width() != distorted.width() || reference.height() != distorted.height() {
        return Err(MediaError::Unsupported(format!(
            "dimension mismatch {}x{} vs {}x{}",
            reference.width(),
            reference.height(),
            distorted.width(),
            distorted.height()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_images_are_perfect() {
        let image = DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(30, 20, |x, y| {
            image::Rgb([x as u8, y as u8, 7])
        }));
        let score = compare(&image, &image).unwrap();
        assert!(score.psnr_db.is_infinite());
        assert!((score.ssim - 1.0).abs() < 1e-9);
    }

    #[test]
    fn noise_lowers_scores() {
        let clean = DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(32, 32, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 8) as u8, 128])
        }));
        let noisy = DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(32, 32, |x, y| {
            let noise = if (x + y) % 2 == 0 { 20 } else { 0 };
            image::Rgb([(x * 4) as u8 + noise, (y * 8) as u8, 128])
        }));
        let score = compare(&clean, &noisy).unwrap();
        assert!(score.psnr_db < 40.0 && score.psnr_db > 10.0);
        assert!(score.ssim < 1.0);
        let small = DynamicImage::ImageRgb8(image::ImageBuffer::new(4, 4));
        assert!(compare(&clean, &small).is_err());
    }
}
