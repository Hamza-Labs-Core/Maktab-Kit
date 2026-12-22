// SPDX-License-Identifier: MPL-2.0
//! Compare the original with the writer's projection *before* any user edit.
//! Exact part equality covers relationship types, namespaced elements, text,
//! attribute values and binary payloads, including extensions we cannot name.
//! Differences in packaging order or compression alone are harmless.
use std::io::{Cursor, Read};
use zip::ZipArchive;

#[derive(Default, Debug)]
pub struct Loss {
    pub comments: bool,
    pub conditional: bool,
    pub pivot: bool,
    pub validation: bool,
    pub animations: bool,
    pub transitions: bool,
    pub audio: bool,
    pub other: bool,
}

impl Loss {
    pub fn inspect(input: &[u8], projection: Option<&[u8]>) -> Self {
        let mut loss = Self::default();
        if loss.compare(input, projection).is_none() {
            loss.other = true;
        }
        loss
    }
    fn compare(&mut self, input: &[u8], projection: Option<&[u8]>) -> Option<()> {
        let mut old = ZipArchive::new(Cursor::new(input)).ok()?;
        let mut new = projection.and_then(|bytes| ZipArchive::new(Cursor::new(bytes)).ok());
        let mut budget = 256 * 1024 * 1024u64;
        for index in 0..old.len() {
            let entry = old.by_index(index).ok()?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().ok()?.into_owned();
            let mut bytes = Vec::new();
            entry.take(budget + 1).read_to_end(&mut bytes).ok()?;
            budget = budget.checked_sub(bytes.len() as u64)?;
            let mut written = Vec::new();
            if let Some(part) = new.as_mut().and_then(|z| z.by_name(&name).ok())
                && part.size() == bytes.len() as u64
                && part
                    .take(bytes.len() as u64 + 1)
                    .read_to_end(&mut written)
                    .is_ok()
                && written == bytes
            {
                continue;
            }
            // Even a known feature can coexist with unknown data in one part.
            self.other = true;
            self.classify(&name);
            if (name.ends_with(".xml") || name.ends_with(".rels"))
                && let Ok(text) = std::str::from_utf8(&bytes)
                && let Ok(doc) = roxmltree::Document::parse_with_options(
                    text,
                    roxmltree::ParsingOptions {
                        nodes_limit: 500_000,
                        ..Default::default()
                    },
                )
            {
                for node in doc.descendants().filter(|n| n.is_element()) {
                    self.classify(node.tag_name().name());
                    for a in node.attributes() {
                        self.classify(a.name());
                        if matches!(a.name(), "Type" | "ContentType" | "Target") {
                            self.classify(a.value());
                        }
                    }
                }
            }
        }
        Some(())
    }
    fn classify(&mut self, s: &str) {
        let s = s.to_ascii_lowercase();
        self.comments |= s.contains("comment");
        self.conditional |= s.contains("conditionalformatting");
        // defaultPivotStyle is common even in workbooks without pivot tables.
        self.pivot |= s.contains("pivottable") || s.contains("pivotcache");
        self.validation |= s.contains("datavalidation");
        self.animations |= s == "timing" || s == "anim";
        self.transitions |= s == "transition";
        self.audio |=
            s.contains("audio") || s == "snd" || s.ends_with(".wav") || s.ends_with(".mp3");
    }
    pub fn warning(&self, rtl: bool) -> String {
        let mut names = Vec::new();
        for (lost, en, ar) in [
            (self.comments, "comments and replies", "التعليقات والردود"),
            (self.conditional, "conditional formatting", "التنسيق الشرطي"),
            (self.pivot, "pivot tables", "الجداول المحورية"),
            (
                self.validation,
                "data validation",
                "قواعد التحقق من البيانات",
            ),
            (self.animations, "animations", "الحركات"),
            (self.transitions, "slide transitions", "انتقالات الشرائح"),
            (self.audio, "audio", "الصوت"),
            (
                self.other,
                "other content or formatting",
                "محتوى أو تنسيق آخر",
            ),
        ] {
            if lost {
                names.push(if rtl { ar } else { en });
            }
        }
        if names.is_empty() {
            String::new()
        } else if rtl {
            format!("قد تفقد عند الحفظ {}. ", names.join("، "))
        } else {
            format!("Saving may remove {}. ", names.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn archive(data: &str) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        w.start_file("sheet.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(data.as_bytes()).unwrap();
        w.finish().unwrap().into_inner()
    }
    #[test]
    fn unknown_attributes_and_relationships() {
        let clean = archive("<root/>");
        assert!(
            Loss::inspect(&clean, Some(&clean))
                .warning(false)
                .is_empty()
        );
        for xml in [
            "<root extra='1'/>",
            "<root><Relationship Type='unknown'/></root>",
            "<root><unknown/></root>",
        ] {
            let loss = Loss::inspect(&archive(xml), Some(&clean));
            assert!(!loss.warning(true).is_empty() && !loss.warning(false).is_empty());
        }
    }
    #[test]
    fn default_style_is_not_a_pivot_table() {
        let loss = Loss::inspect(
            &archive("<tableStyles defaultPivotStyle='PivotStyleLight16'/>"),
            None,
        );
        assert!(!loss.pivot);
        assert!(loss.other);
    }
    #[test]
    fn names_known_losses() {
        let loss = Loss::inspect(
            &archive(
                "<root><threadedComment/><pivotTable/><conditionalFormatting/><dataValidation/><timing/><transition/><snd/></root>",
            ),
            None,
        );
        assert!(
            loss.comments
                && loss.conditional
                && loss.pivot
                && loss.validation
                && loss.animations
                && loss.transitions
                && loss.audio
        );
    }
}
