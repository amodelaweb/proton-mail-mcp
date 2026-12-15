//! PDF, DOCX, XLSX and PPTX files and a zip bomb, built in code (after crates/extract/tests/common, without flate2).
#![allow(dead_code)]

fn pdf_string(text: &str) -> String {
    format!(
        "({})",
        text.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    )
}

fn assemble_pdf(objects: &[Vec<u8>], trailer_extra: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend(body);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R{trailer_extra} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn pages_object(kids: &[usize]) -> Vec<u8> {
    let refs: Vec<String> = kids.iter().map(|k| format!("{k} 0 R")).collect();
    format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        refs.join(" "),
        kids.len()
    )
    .into_bytes()
}

/// Each page draws its text; `encrypt` adds a Standard security handler with a non-empty user password.
pub fn build_pdf(pages: &[&str], encrypt: bool) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec![
        Vec::new(),
        Vec::new(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let mut kids = Vec::new();
    for text in pages {
        let stream = text
            .split('\n')
            .enumerate()
            .map(|(i, line)| {
                format!(
                    "BT /F1 12 Tf 72 {} Td {} Tj ET",
                    720 - i * 16,
                    pdf_string(line)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            )
            .into_bytes(),
        );
        let content = objects.len();
        objects.push(
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {content} 0 R >>")
                .into_bytes(),
        );
        kids.push(objects.len());
    }
    objects[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
    objects[1] = pages_object(&kids);
    let mut trailer = String::new();
    if encrypt {
        objects.push(
            format!(
                "<< /Filter /Standard /V 1 /R 2 /O <{}> /U <{}> /P -4 >>",
                "8f3a".repeat(16),
                "17c2".repeat(16)
            )
            .into_bytes(),
        );
        trailer = format!(
            " /Encrypt {} 0 R /ID [<{}> <{}>]",
            objects.len(),
            "ab".repeat(16),
            "ab".repeat(16)
        );
    }
    assemble_pdf(&objects, &trailer)
}

/// Pages that each draw one image and no text, like a scan.
pub fn build_image_pdf(page_count: usize) -> Vec<u8> {
    let size = 32;
    let pixels: Vec<u8> = (0..size * size * 3)
        .map(|i| ((i * 37) % 256) as u8)
        .collect();
    build_scan_pdf(page_count, size, size, "DeviceRGB", &pixels, (200, 200))
}

/// `page_count` pages that each draw the same raw image (8 bits per component), `drawn` points wide and high.
pub fn build_scan_pdf(
    page_count: usize,
    width: usize,
    height: usize,
    color_space: &str,
    pixels: &[u8],
    drawn: (usize, usize),
) -> Vec<u8> {
    let mut image = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /{color_space} /BitsPerComponent 8 /Length {} >>\nstream\n",
        pixels.len()
    )
    .into_bytes();
    image.extend(pixels);
    image.extend(b"\nendstream");
    let mut objects: Vec<Vec<u8>> = vec![Vec::new(), Vec::new(), image];
    let mut kids = Vec::new();
    for _ in 0..page_count {
        let stream = format!("q {} 0 0 {} 100 400 cm /Im1 Do Q", drawn.0, drawn.1);
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            )
            .into_bytes(),
        );
        let content = objects.len();
        objects.push(
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im1 3 0 R >> >> /Contents {content} 0 R >>")
                .into_bytes(),
        );
        kids.push(objects.len());
    }
    objects[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
    objects[1] = pages_object(&kids);
    assemble_pdf(&objects, "")
}

/// A ZIP entry: `deflated` holds raw deflate data (method 8), otherwise `data` is stored (method 0). The reader
/// does not check CRCs, so they are left 0. `declared_size` may lie.
pub struct ZipEntry {
    pub name: String,
    pub data: Vec<u8>,
    pub deflated: bool,
    pub declared_size: u32,
}

pub fn stored(name: &str, data: impl Into<Vec<u8>>) -> ZipEntry {
    let data = data.into();
    ZipEntry {
        name: name.into(),
        declared_size: data.len() as u32,
        data,
        deflated: false,
    }
}

pub fn build_zip(entries: &[ZipEntry]) -> Vec<u8> {
    let mut locals = Vec::new();
    let mut centrals = Vec::new();
    for entry in entries {
        let offset = locals.len() as u32;
        let method: u16 = if entry.deflated { 8 } else { 0 };
        let name = entry.name.as_bytes();
        locals.extend(0x0403_4b50u32.to_le_bytes());
        locals.extend(20u16.to_le_bytes());
        locals.extend(0x800u16.to_le_bytes());
        locals.extend(method.to_le_bytes());
        locals.extend([0u8; 8]);
        locals.extend((entry.data.len() as u32).to_le_bytes());
        locals.extend(entry.declared_size.to_le_bytes());
        locals.extend((name.len() as u16).to_le_bytes());
        locals.extend(0u16.to_le_bytes());
        locals.extend(name);
        locals.extend(&entry.data);

        centrals.extend(0x0201_4b50u32.to_le_bytes());
        centrals.extend(20u16.to_le_bytes());
        centrals.extend(20u16.to_le_bytes());
        centrals.extend(0x800u16.to_le_bytes());
        centrals.extend(method.to_le_bytes());
        centrals.extend([0u8; 8]);
        centrals.extend((entry.data.len() as u32).to_le_bytes());
        centrals.extend(entry.declared_size.to_le_bytes());
        centrals.extend((name.len() as u16).to_le_bytes());
        centrals.extend([0u8; 12]);
        centrals.extend(offset.to_le_bytes());
        centrals.extend(name);
    }
    let mut out = locals;
    let cd_offset = out.len() as u32;
    let cd_size = centrals.len() as u32;
    out.extend(centrals);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend((entries.len() as u16).to_le_bytes());
    out.extend(cd_size.to_le_bytes());
    out.extend(cd_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

/// Raw deflate (fixed Huffman) of `count` zero bytes: a literal 0, then length-258 matches at distance 1.
pub fn deflate_zeros(count: usize) -> Vec<u8> {
    struct Bits {
        out: Vec<u8>,
        acc: u32,
        n: u32,
    }
    impl Bits {
        fn put(&mut self, value: u32, bits: u32) {
            self.acc |= value << self.n;
            self.n += bits;
            while self.n >= 8 {
                self.out.push(self.acc as u8);
                self.acc >>= 8;
                self.n -= 8;
            }
        }
        /// Huffman codes go most significant bit first.
        fn code(&mut self, code: u32, bits: u32) {
            let reversed = (0..bits).fold(0, |acc, i| acc | (((code >> i) & 1) << (bits - 1 - i)));
            self.put(reversed, bits);
        }
    }
    let mut bits = Bits {
        out: Vec::new(),
        acc: 0,
        n: 0,
    };
    bits.put(1, 1); // BFINAL
    bits.put(1, 2); // fixed Huffman
    bits.code(0x30, 8); // literal 0
    let mut left = count - 1;
    while left >= 258 {
        bits.code(0xC5, 8); // length 258 (code 285)
        bits.code(0, 5); // distance 1
        left -= 258;
    }
    for _ in 0..left {
        bits.code(0x30, 8);
    }
    bits.code(0, 7); // end of block
    bits.put(0, 7);
    bits.out
}

pub const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
const W: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
const R: &str = r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

fn relationships(targets: &[(String, String)]) -> String {
    let rels: String = targets
        .iter()
        .map(|(id, target)| format!(r#"<Relationship Id="{id}" Type="x" Target="{target}"/>"#))
        .collect();
    format!(
        r#"{XML}<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{rels}</Relationships>"#
    )
}

pub fn build_docx(text: &str) -> Vec<u8> {
    build_zip(&[
        stored("[Content_Types].xml", format!("{XML}<Types/>")),
        stored(
            "word/document.xml",
            format!(
                r#"{XML}<w:document {W}><w:body><w:p><w:r><w:t xml:space="preserve">{text}</w:t></w:r></w:p></w:body></w:document>"#
            ),
        ),
    ])
}

/// One sheet `name` with one row: a shared string, then a number.
pub fn build_xlsx(name: &str, label: &str, number: i64) -> Vec<u8> {
    build_zip(&[
        stored("[Content_Types].xml", format!("{XML}<Types/>")),
        stored(
            "xl/worksheets/sheet1.xml",
            format!(
                r#"{XML}<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>{number}</v></c></row></sheetData></worksheet>"#
            ),
        ),
        stored(
            "xl/workbook.xml",
            format!(
                r#"{XML}<workbook {R}><sheets><sheet name="{name}" sheetId="1" r:id="rId1"/></sheets></workbook>"#
            ),
        ),
        stored(
            "xl/_rels/workbook.xml.rels",
            relationships(&[("rId1".into(), "worksheets/sheet1.xml".into())]),
        ),
        stored(
            "xl/sharedStrings.xml",
            format!(r#"{XML}<sst count="1"><si><t>{label}</t></si></sst>"#),
        ),
    ])
}

/// One slide with one paragraph.
pub fn build_pptx(text: &str) -> Vec<u8> {
    build_zip(&[
        stored("[Content_Types].xml", format!("{XML}<Types/>")),
        stored(
            "ppt/slides/slide1.xml",
            format!(
                r#"{XML}<p:sld xmlns:a="a" xmlns:p="p"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
            ),
        ),
        stored(
            "ppt/presentation.xml",
            format!(
                r#"{XML}<p:presentation xmlns:p="p" {R}><p:sldIdLst><p:sldId id="256" r:id="rId10"/></p:sldIdLst></p:presentation>"#
            ),
        ),
        stored(
            "ppt/_rels/presentation.xml.rels",
            relationships(&[("rId10".into(), "slides/slide1.xml".into())]),
        ),
    ])
}
