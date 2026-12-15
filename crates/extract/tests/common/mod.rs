//! DOCX / XLSX / PPTX files and PDFs built in code for the tests: no binary fixtures. `build_zip` writes a plain ZIP;
//! an entry can lie about its uncompressed size (`declared_size`) to build a bomb.
#![allow(dead_code)]

use std::io::Write;

use flate2::Compression;
use flate2::write::DeflateEncoder;

pub struct ZipEntry {
    pub name: String,
    pub data: Vec<u8>,
    pub store: bool,
    pub declared_size: Option<u32>,
}

pub fn entry(name: &str, data: impl Into<Vec<u8>>) -> ZipEntry {
    ZipEntry {
        name: name.into(),
        data: data.into(),
        store: false,
        declared_size: None,
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("deflate");
    encoder.finish().expect("deflate")
}

pub fn build_zip(entries: &[ZipEntry]) -> Vec<u8> {
    let mut locals = Vec::new();
    let mut centrals = Vec::new();
    for entry in entries {
        let offset = locals.len() as u32;
        let method: u16 = if entry.store { 0 } else { 8 };
        let body = if entry.store {
            entry.data.clone()
        } else {
            deflate(&entry.data)
        };
        let name = entry.name.as_bytes();
        let size = entry.declared_size.unwrap_or(entry.data.len() as u32);
        let crc = crc32(&entry.data);
        locals.extend(0x0403_4b50u32.to_le_bytes());
        locals.extend(20u16.to_le_bytes());
        locals.extend(0x800u16.to_le_bytes());
        locals.extend(method.to_le_bytes());
        locals.extend([0u8; 4]);
        locals.extend(crc.to_le_bytes());
        locals.extend((body.len() as u32).to_le_bytes());
        locals.extend(size.to_le_bytes());
        locals.extend((name.len() as u16).to_le_bytes());
        locals.extend(0u16.to_le_bytes());
        locals.extend(name);
        locals.extend(&body);

        centrals.extend(0x0201_4b50u32.to_le_bytes());
        centrals.extend(20u16.to_le_bytes());
        centrals.extend(20u16.to_le_bytes());
        centrals.extend(0x800u16.to_le_bytes());
        centrals.extend(method.to_le_bytes());
        centrals.extend([0u8; 4]);
        centrals.extend(crc.to_le_bytes());
        centrals.extend((body.len() as u32).to_le_bytes());
        centrals.extend(size.to_le_bytes());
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

pub const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
const W: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
const R: &str = r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

pub fn para(runs: &[&str]) -> String {
    format!(
        r#"<w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="720"/></w:tabs></w:pPr>{}</w:p>"#,
        runs.concat()
    )
}

pub fn run(text: &str) -> String {
    format!(r#"<w:r><w:t xml:space="preserve">{text}</w:t></w:r>"#)
}

pub const TAB_RUN: &str = "<w:r><w:tab/></w:r>";

pub fn build_docx(body: &str) -> Vec<u8> {
    build_docx_with(body, "word/document.xml", XML)
}

pub fn build_docx_with(body: &str, document_name: &str, prolog: &str) -> Vec<u8> {
    build_zip(&[
        entry("[Content_Types].xml", format!("{XML}<Types/>")),
        entry(
            document_name,
            format!("{prolog}<w:document {W}><w:body>{body}</w:body></w:document>"),
        ),
    ])
}

fn relationships(targets: &[(String, String)]) -> String {
    let rels: String = targets
        .iter()
        .map(|(id, target)| format!(r#"<Relationship Id="{id}" Type="x" Target="{target}"/>"#))
        .collect();
    format!(
        r#"{XML}<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{rels}</Relationships>"#
    )
}

pub enum Cell {
    S(&'static str),
    N(f64),
    B(bool),
    Inline(&'static str),
}

pub struct Sheet {
    pub name: &'static str,
    pub rows: Vec<Vec<Cell>>,
    pub target: Option<&'static str>,
}

pub fn build_xlsx(sheets: &[Sheet]) -> Vec<u8> {
    let mut shared: Vec<&str> = Vec::new();
    let mut entries = vec![entry("[Content_Types].xml", format!("{XML}<Types/>"))];
    let mut workbook_sheets = String::new();
    let mut rels = Vec::new();
    for (index, sheet) in sheets.iter().enumerate() {
        let id = format!("rId{}", index + 1);
        workbook_sheets.push_str(&format!(
            r#"<sheet name="{}" sheetId="{}" r:id="{id}"/>"#,
            sheet.name,
            index + 1
        ));
        let target = sheet.target.map_or_else(
            || format!("worksheets/sheet{}.xml", index + 1),
            str::to_string,
        );
        rels.push((id, target));
        let mut rows = String::new();
        for (r, cells) in sheet.rows.iter().enumerate() {
            rows.push_str(&format!(r#"<row r="{}">"#, r + 1));
            for (c, cell) in cells.iter().enumerate() {
                let reference = format!("{}{}", char::from(b'A' + c as u8), r + 1);
                rows.push_str(&match cell {
                    Cell::S(text) => {
                        shared.push(text);
                        format!(
                            r#"<c r="{reference}" t="s"><v>{}</v></c>"#,
                            shared.len() - 1
                        )
                    }
                    Cell::N(n) => format!(r#"<c r="{reference}"><f>SUM(A1)</f><v>{n}</v></c>"#),
                    Cell::B(b) => {
                        format!(r#"<c r="{reference}" t="b"><v>{}</v></c>"#, u8::from(*b))
                    }
                    Cell::Inline(text) => {
                        format!(r#"<c r="{reference}" t="inlineStr"><is><t>{text}</t></is></c>"#)
                    }
                });
            }
            rows.push_str("</row>");
        }
        if sheet.target.is_none() {
            entries.push(entry(
                &format!("xl/worksheets/sheet{}.xml", index + 1),
                format!("{XML}<worksheet><sheetData>{rows}</sheetData></worksheet>"),
            ));
        }
    }
    entries.push(entry(
        "xl/workbook.xml",
        format!("{XML}<workbook {R}><sheets>{workbook_sheets}</sheets></workbook>"),
    ));
    entries.push(entry("xl/_rels/workbook.xml.rels", relationships(&rels)));
    let items: String = shared
        .iter()
        .map(|text| format!("<si><r><t>{text}</t></r><rPh><t>PHONETIC</t></rPh></si>"))
        .collect();
    entries.push(entry(
        "xl/sharedStrings.xml",
        format!(r#"{XML}<sst count="{}">{items}</sst>"#, shared.len()),
    ));
    build_zip(&entries)
}

/// `slides`: paragraphs per slide; `order` lists the slide indexes in presentation order.
pub fn build_pptx(slides: &[Vec<String>], order: &[usize]) -> Vec<u8> {
    let mut entries = vec![entry("[Content_Types].xml", format!("{XML}<Types/>"))];
    for (index, paragraphs) in slides.iter().enumerate() {
        let body: String = paragraphs
            .iter()
            .map(|text| format!("<a:p><a:r><a:t>{text}</a:t></a:r></a:p>"))
            .collect();
        entries.push(entry(
            &format!("ppt/slides/slide{}.xml", index + 1),
            format!(r#"{XML}<p:sld xmlns:a="a" xmlns:p="p"><p:cSld><p:spTree><p:sp><p:txBody>{body}</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#),
        ));
    }
    let ids: String = order
        .iter()
        .enumerate()
        .map(|(position, index)| {
            format!(
                r#"<p:sldId id="{}" r:id="rId{}"/>"#,
                256 + position,
                index + 10
            )
        })
        .collect();
    entries.push(entry(
        "ppt/presentation.xml",
        format!(r#"{XML}<p:presentation xmlns:p="p" {R}><p:sldIdLst>{ids}</p:sldIdLst></p:presentation>"#),
    ));
    let rels: Vec<(String, String)> = (0..slides.len())
        .map(|i| {
            (
                format!("rId{}", i + 10),
                format!("slides/slide{}.xml", i + 1),
            )
        })
        .collect();
    entries.push(entry(
        "ppt/_rels/presentation.xml.rels",
        relationships(&rels),
    ));
    build_zip(&entries)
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

fn pdf_string(text: &str) -> String {
    format!(
        "({})",
        text.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    )
}

/// Each page is the text drawn on it, or `None` for a page that only draws a line (no text layer). `encrypt` adds a
/// Standard security handler whose user password is not empty.
pub fn build_pdf(pages: &[Option<&str>], encrypt: bool) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec![
        Vec::new(),
        Vec::new(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    let mut kids = Vec::new();
    for text in pages {
        let stream = match text {
            None => "0 0 m 200 200 l S".to_string(),
            Some(text) => text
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
                .join("\n"),
        };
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
    let kid_refs: Vec<String> = kids.iter().map(|k| format!("{k} 0 R")).collect();
    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kid_refs.join(" "),
        kids.len()
    )
    .into_bytes();
    let mut trailer = String::new();
    if encrypt {
        let hex = "8f3a".repeat(16);
        objects.push(
            format!(
                "<< /Filter /Standard /V 1 /R 2 /O <{hex}> /U <{}> /P -4 >>",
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

/// A PDF whose pages each draw one image and no text, like a scan.
pub fn build_image_pdf(page_count: usize) -> Vec<u8> {
    let size = 32;
    let pixels: Vec<u8> = (0..size * size * 3)
        .map(|i| ((i * 37) % 256) as u8)
        .collect();
    build_scan_pdf(size, size, "DeviceRGB", &pixels, page_count)
}

/// A PDF whose pages each draw the same raw 8-bit image (`color_space` DeviceGray or DeviceRGB) and no text.
pub fn build_scan_pdf(
    width: usize,
    height: usize,
    color_space: &str,
    pixels: &[u8],
    page_count: usize,
) -> Vec<u8> {
    let mut objects: Vec<Vec<u8>> = vec![Vec::new(), Vec::new()];
    let mut image = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /{color_space} /BitsPerComponent 8 /Length {} >>\nstream\n",
        pixels.len()
    )
    .into_bytes();
    image.extend(pixels);
    image.extend(b"\nendstream");
    objects.push(image);
    let image_ref = objects.len();
    let mut kids = Vec::new();
    for _ in 0..page_count {
        let stream = "q 200 0 0 200 100 400 cm /Im1 Do Q";
        objects.push(
            format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            )
            .into_bytes(),
        );
        let content = objects.len();
        objects.push(
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im1 {image_ref} 0 R >> >> /Contents {content} 0 R >>")
                .into_bytes(),
        );
        kids.push(objects.len());
    }
    objects[0] = b"<< /Type /Catalog /Pages 2 0 R >>".to_vec();
    let kid_refs: Vec<String> = kids.iter().map(|k| format!("{k} 0 R")).collect();
    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kid_refs.join(" "),
        kids.len()
    )
    .into_bytes();
    assemble_pdf(&objects, "")
}

/// A shell script in its own temporary directory; the directory lives as long as the returned guard.
#[cfg(unix)]
pub fn script(body: &str, name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join(name);
    write_executable(&file, &format!("#!/bin/sh\n{body}\n"));
    (dir, file)
}

/// Writes an executable script from a child process. If this process opened the file for writing, a child that
/// another test forks at that moment would inherit the open file, and running the script would then fail on Linux
/// with "Text file busy" (ETXTBSY).
#[cfg(unix)]
pub fn write_executable(path: &std::path::Path, contents: &str) {
    use std::io::Write;
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("start sh");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(contents.as_bytes())
        .expect("write script");
    assert!(
        child.wait().expect("wait sh").success(),
        "writing {}",
        path.display()
    );
}
