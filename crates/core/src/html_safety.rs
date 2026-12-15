//! HTML rules shared by outgoing mail (smtp) and the printable export (mail_print).

use regex::Regex;

/// An embedded raster image: `data:image/(png|jpeg|gif);base64,...`.
pub fn data_image_src() -> &'static Regex {
    regex!(r"(?i)^data:image/(png|jpe?g|gif);base64,[a-z0-9+/=\s]+$")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_base64_raster_images_match() {
        assert!(data_image_src().is_match("data:image/PNG;base64,iVBORw0K\nGgo="));
        assert!(data_image_src().is_match("data:image/jpg;base64,AAAA"));
        assert!(!data_image_src().is_match("data:image/svg+xml;base64,PHN2Zz4="));
        assert!(!data_image_src().is_match(" data:image/png;base64,AAAA"));
        assert!(!data_image_src().is_match("data:image/png,AAAA"));
    }
}
