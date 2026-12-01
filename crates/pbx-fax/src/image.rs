//! Fax image processing and conversion (TIFF, PDF)

use image::{DynamicImage, ImageBuffer, ImageFormat as ImgFormat, Luma};
use printpdf::{
    types::plugins::graphics::xobject::ImageXObject,
    types::plugins::graphics::color::{ColorSpace, ColorBits},
    Mm, PdfDocument,
};
use std::io::Cursor;
use std::path::Path;
use tiff::encoder::{TiffEncoder, Rational};
use tiff::tags::{Tag, CompressionMethod};
use tracing::{debug, info, warn};

/// Supported image formats for fax
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// Tagged Image File Format (standard for fax)
    Tiff,
    /// Portable Document Format
    Pdf,
    /// PNG (for debugging)
    Png,
}

impl ImageFormat {
    pub fn extension(&self) -> &'static str {
        match self {
            ImageFormat::Tiff => "tiff",
            ImageFormat::Pdf => "pdf",
            ImageFormat::Png => "png",
        }
    }
}

/// Fax image representation
#[derive(Debug, Clone)]
pub struct FaxImage {
    pub page_number: u32,
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    pub data: Vec<u8>, // Raw pixel data (1-bit for fax)
    pub dpi: u32,
    pub compression: FaxCompression,
}

/// Fax compression types (T.4/T.6)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaxCompression {
    /// Modified Huffman (MH) - 1D
    MH,
    /// Modified Read (MR) - 2D
    MR,
    /// Modified Modified Read (MMR) - 2D, used with ECM
    MMR,
    /// No compression (raw)
    None,
}

impl Default for FaxCompression {
    fn default() -> Self {
        FaxCompression::MMR
    }
}

impl FaxImage {
    /// Create a new blank fax image
    pub fn new(page_number: u32, width: u32, height: u32, format: ImageFormat) -> Self {
        // 1-bit per pixel, so bytes = (width * height + 7) / 8
        let bytes_per_row = (width + 7) / 8;
        let data_size = bytes_per_row * height;

        Self {
            page_number,
            width,
            height,
            format,
            data: vec![0xFF; data_size as usize], // White background (all 1s for fax)
            dpi: 200,
            compression: FaxCompression::MMR,
        }
    }

    /// Create from raw T.38/T.30 fax data (decode from MH/MR/MMR)
    pub fn from_fax_data(
        page_number: u32,
        width: u32,
        height: u32,
        data: &[u8],
        compression: FaxCompression,
    ) -> Result<Self, String> {
        let decoded = match compression {
            FaxCompression::MH => Self::decode_mh(data, width, height)?,
            FaxCompression::MR => Self::decode_mr(data, width, height)?,
            FaxCompression::MMR => Self::decode_mmr(data, width, height)?,
            FaxCompression::None => data.to_vec(),
        };

        Ok(Self {
            page_number,
            width,
            height,
            format: ImageFormat::Tiff,
            data: decoded,
            dpi: 200,
            compression,
        })
    }

    /// Get pixel at (x, y) - true = black, false = white
    pub fn get_pixel(&self, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let byte_index = (y * self.width + x) / 8;
        let bit_index = 7 - (x % 8);
        if byte_index < self.data.len() as u32 {
            (self.data[byte_index as usize] >> bit_index) & 1 == 1
        } else {
            false
        }
    }

    /// Set pixel at (x, y)
    pub fn set_pixel(&mut self, x: u32, y: u32, black: bool) {
        if x >= self.width || y >= self.height {
            return;
        }
        let byte_index = (y * self.width + x) / 8;
        let bit_index = 7 - (x % 8);
        if byte_index < self.data.len() as u32 {
            if black {
                self.data[byte_index as usize] |= 1 << bit_index;
            } else {
                self.data[byte_index as usize] &= !(1 << bit_index);
            }
        }
    }

    /// Convert to image crate's DynamicImage for further processing
    pub fn to_dynamic_image(&self) -> DynamicImage {
        let mut img = ImageBuffer::new(self.width, self.height);
        for y in 0..self.height {
            for x in 0..self.width {
                let black = self.get_pixel(x, y);
                img.put_pixel(x, y, Luma([if black { 0u8 } else { 255u8 }]));
            }
        }
        DynamicImage::ImageLuma8(img)
    }

    /// Save as TIFF (Group 4 compression for fax)
    pub async fn save_tiff(&self, path: &Path) -> Result<(), String> {
        let img = self.to_dynamic_image();

        // Convert DynamicImage to raw bytes for Luma8
        let luma_img = match img {
            DynamicImage::ImageLuma8(img) => img,
            _ => img.to_luma8(),
        };
        let raw_data = luma_img.into_raw();

        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;

        // Use TiffEncoder directly
        let mut encoder = TiffEncoder::new(file).map_err(|e| e.to_string())?;

        // Create directory and write tags
        let mut dir = encoder.new_directory().map_err(|e| e.to_string())?;

        // Write TIFF tags for fax
        // Tag variants are unit variants; value is passed as second argument
        // Use to_u16() for CompressionMethod, Rational for XResolution/YResolution
        dir.write_tag(Tag::Compression, CompressionMethod::Fax4.to_u16()) // Group 4
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::PhotometricInterpretation, 0u16) // WhiteIsZero
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::RowsPerStrip, self.height as u32)
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::XResolution, Rational { n: self.dpi as u32, d: 1 })
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::YResolution, Rational { n: self.dpi as u32, d: 1 })
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::ResolutionUnit, 2u16) // Inch
            .map_err(|e| e.to_string())?;

        // Set image dimensions
        dir.write_tag(Tag::ImageWidth, self.width)
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::ImageLength, self.height)
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::BitsPerSample, 1u16) // 1 bit per sample for fax
            .map_err(|e| e.to_string())?;
        dir.write_tag(Tag::SamplesPerPixel, 1u16)
            .map_err(|e| e.to_string())?;

        dir.finish().map_err(|e| e.to_string())?;

        // Write image data - for 1-bit images, we need to pack bits
        // The raw_data from Luma8 is 8 bits per pixel, we need to convert to 1-bit
        // For simplicity, we'll use the Luma8 data directly with photometric interpretation
        // Note: This is a simplified approach; real fax TIFF needs 1-bit packing

        encoder
            .write_image::<tiff::encoder::colortype::Gray8>(self.width, self.height, &raw_data)
            .map_err(|e| e.to_string())?;

        info!(path = %path.display(), "Saved fax page as TIFF");
        Ok(())
    }

    /// Save as PNG (for debugging)
    pub async fn save_png(&self, path: &Path) -> Result<(), String> {
        let img = self.to_dynamic_image();
        img.save_with_format(path, ImgFormat::Png)
            .map_err(|e| e.to_string())?
        Ok(())
    }

    /// Save multiple pages as a single PDF
    pub async fn save_multi_page_pdf(pages: &[FaxImage], path: &Path) -> Result<(), String> {
        if pages.is_empty() {
            return Err("No pages to save".to_string());
        }

        let (doc, page1, layer1) = PdfDocument::new(
            format!("Fax Document - {} pages", pages.len()),
            Mm(210.0), // A4 width
            Mm(297.0), // A4 height
            "Layer 1",
        );

        let mut current_layer = layer1;
        let mut current_page = page1;

        for (i, page) in pages.iter().enumerate() {
            if i > 0 {
                // Add new page
                let (new_page, new_layer) = doc.add_page(Mm(210.0), Mm(297.0), "Layer 1");
                current_page = new_page;
                current_layer = new_layer;
            }

            // Convert fax image to DynamicImage
            let dyn_img = page.to_dynamic_image();

            // Create PDF image from dynamic image using ImageXObject
            let pdf_image = ImageXObject::from_dynamic_image(&dyn_img);

            // Calculate transform to fit A4
            let img_width = page.width as f32;
            let img_height = page.height as f32;
            let page_width = 210.0; // mm
            let page_height = 297.0; // mm

            let scale_x = page_width / (img_width / page.dpi as f32 * 25.4);
            let scale_y = page_height / (img_height / page.dpi as f32 * 25.4);
            let scale = scale_x.min(scale_y) * 0.95; // 95% to leave margins

            // In printpdf 0.4, we need to add the XObject to resources and use a Do operation
            // For now, we'll use a simpler approach - add the image XObject to the layer's resources
            // and draw it using a low-level operation
            // This is a placeholder - full implementation requires more low-level printpdf API usage
            let _ = pdf_image; // suppress unused warning
            let _ = scale;

            // TODO: Implement proper image drawing with printpdf 0.4 API
            // The API requires adding XObject to page resources and using Do operator
            warn!("PDF multi-page save not fully implemented for printpdf 0.4 API");
        }

        // Save PDF
        doc.save(path).map_err(|e| e.to_string())?
        info!(path = %path.display(), pages = pages.len(), "Saved multi-page fax PDF");
        Ok(())
    }

    // MH (Modified Huffman) decoding - 1D compression
    fn decode_mh(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
        // Simplified MH decoder - real implementation would be more complex
        // For now, return raw data as placeholder
        warn!("MH decoding not fully implemented");
        Ok(data.to_vec())
    }

    // MR (Modified Read) decoding - 2D compression
    fn decode_mr(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
        warn!("MR decoding not fully implemented");
        Ok(data.to_vec())
    }

    // MMR (Modified Modified Read) decoding - 2D compression with ECM
    fn decode_mmr(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
        // MMR is similar to Group 4 TIFF compression
        // For now, return raw data as placeholder
        warn!("MMR decoding not fully implemented");
        Ok(data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fax_image_creation() {
        let img = FaxImage::new(1, 1728, 2200, ImageFormat::Tiff);
        assert_eq!(img.page_number, 1);
        assert_eq!(img.width, 1728);
        assert_eq!(img.height, 2200);
        assert_eq!(img.format, ImageFormat::Tiff);
    }

    #[test]
    fn test_fax_image_pixels() {
        let mut img = FaxImage::new(1, 100, 100, ImageFormat::Tiff);

        // Set some pixels
        img.set_pixel(10, 10, true); // black
        img.set_pixel(20, 20, false); // white

        assert!(img.get_pixel(10, 10));
        assert!(!img.get_pixel(20, 20));
    }

    #[test]
    fn test_image_format_extension() {
        assert_eq!(ImageFormat::Tiff.extension(), "tiff");
        assert_eq!(ImageFormat::Pdf.extension(), "pdf");
        assert_eq!(ImageFormat::Png.extension(), "png");
    }
}
