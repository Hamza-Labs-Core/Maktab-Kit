// SPDX-License-Identifier: MPL-2.0
//! Compare the original with the writer's projection *before* any user edit.
//! Part comparison covers relationship types, namespaced elements, text,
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
    features: std::collections::BTreeSet<(&'static str, &'static str)>,
    unknown: std::collections::BTreeSet<String>,
}

// XML writers can change quoting, indentation and attribute order. Walk both
// trees in lockstep, retaining unknown markup, prefix bindings and text (even
// whitespace-only runs). Never normalize binary parts or compare lossy parses.
pub fn same_xml(a: &[u8], b: &[u8]) -> bool {
    fn parse(bytes: &[u8]) -> Option<roxmltree::Document<'_>> {
        roxmltree::Document::parse_with_options(
            std::str::from_utf8(bytes).ok()?,
            roxmltree::ParsingOptions {
                nodes_limit: 500_000,
                ..Default::default()
            },
        )
        .ok()
    }
    let (Some(a), Some(b)) = (parse(a), parse(b)) else {
        return false;
    };
    fn indent(n: roxmltree::Node<'_, '_>) -> bool {
        n.is_text()
            && n.text()
                .unwrap_or("")
                .chars()
                .all(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
    }
    let mut pending = vec![(a.root(), b.root(), false)];
    while let Some((x, y, preserve)) = pending.pop() {
        if x.node_type() != y.node_type()
            || x.tag_name() != y.tag_name()
            || x.pi() != y.pi()
            || (!x.is_element() && x.text() != y.text())
            || x.attributes().len() > 128
            || x.attributes().len() != y.attributes().len()
            || !x.attributes().all(|attr| {
                y.attributes().any(|v| {
                    v.name() == attr.name()
                        && v.namespace() == attr.namespace()
                        && v.value() == attr.value()
                })
            })
        {
            return false;
        }
        let preserve = preserve
            || x.attribute(("http://www.w3.org/XML/1998/namespace", "space")) == Some("preserve");
        // Pretty printers also indent empty sheet views and empty sheets.
        // These containers have no text content. A blank cell string does.
        let sheet_container = x.tag_name().namespace()
            == Some("http://schemas.openxmlformats.org/spreadsheetml/2006/main")
            && matches!(x.tag_name().name(), "sheetView" | "sheetData");
        let ignore_indent = !preserve
            && (sheet_container || x.first_element_child().is_some())
            && !x
                .children()
                .chain(y.children())
                .any(|c| c.is_text() && !indent(c));
        let mut right = y.children().filter(|c| !ignore_indent || !indent(*c));
        for child in x.children().filter(|c| !ignore_indent || !indent(*c)) {
            let Some(other) = right.next() else {
                return false;
            };
            pending.push((child, other, preserve));
        }
        if right.next().is_some() {
            return false;
        }
    }
    true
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
        let mut output_budget = 256 * 1024 * 1024u64;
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
                && part.size() <= output_budget
                && part
                    .take(output_budget + 1)
                    .read_to_end(&mut written)
                    .is_ok()
            {
                output_budget = output_budget.checked_sub(written.len() as u64)?;
                if written == bytes
                    || ((name.ends_with(".xml") || name.ends_with(".rels"))
                        && same_xml(&bytes, &written))
                {
                    continue;
                }
            }
            // Office makes a new calculation order and preview by itself.
            if name == "xl/calcChain.xml" || name.starts_with("docProps/thumbnail.") {
                continue;
            }
            // Even a known feature can coexist with unknown data in one part.
            self.classify_part(&name);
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
                    if node.has_tag_name("Relationship")
                        && let Some(kind) = node.attribute("Type")
                    {
                        self.classify(kind.rsplit('/').next().unwrap_or_default());
                    }
                }
            }
        }
        Some(())
    }
    fn classify_part(&mut self, path: &str) {
        let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
        let stem = file
            .strip_suffix(".xml")
            .unwrap_or(file)
            .trim_end_matches(|c: char| c.is_ascii_digit());
        let key = match (dir, stem) {
            ("ppt", "authors" | "commentAuthors") | ("xl/persons", "person") => "comments",
            ("ppt/comments", _) if file.starts_with("modernComment_") && file.ends_with(".xml") => {
                "comments"
            }
            ("xl/drawings" | "ppt/drawings", _) if file.ends_with(".vml") => "drawing",
            ("xl/embeddings" | "ppt/embeddings", _) => "embedded",
            ("ppt", "presProps" | "viewProps" | "revisionInfo") => "properties",
            ("xl/printerSettings" | "ppt/printerSettings", _) if file.ends_with(".bin") => {
                "printSettings"
            }
            ("xl", "connections") => "connections",
            ("ppt/layouts", "layout") => "sld",
            ("xl/pivotTables", "pivotTable")
            | ("xl/pivotCache", "pivotCacheDefinition" | "pivotCacheRecords") => "pivotTable",
            ("xl/slicers", "slicer") | ("xl/slicerCaches", "slicerCache") => "slicer",
            ("xl/externalLinks", "externalLink") => "externalLink",
            ("xl/charts" | "ppt/charts", "chart") => "chart",
            ("customXml", "item" | "itemProps") => "customXml",
            (
                "ppt/diagrams" | "xl/diagrams",
                "data" | "drawing" | "colors" | "layout" | "quickStyle",
            ) => "diagramData",
            ("ppt/slideMasters", "slideMaster")
            | ("ppt/notesMasters", "notesMaster")
            | ("ppt/handoutMasters", "handoutMaster") => "slideMaster",
            (
                "xl" | "ppt/comments" | "xl/threadedComments" | "xl/comments",
                "comment" | "comments" | "threadedComment",
            ) => "comments",
            ("ppt/media", _) => match file
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "mp4" | "mov" | "avi" | "wmv" | "m4v" | "webm" => "video",
                "wav" | "mp3" | "m4a" | "wma" | "ogg" => "audio",
                "png" | "jpg" | "jpeg" | "svg" | "gif" | "emf" | "wmf" => "image",
                _ => "unknown",
            },
            ("xl/media", _) => "image",
            ("xl" | "ppt", "vbaProject.bin") => "vbaProject",
            ("docProps", "core" | "app" | "custom") => "properties",
            ("xl/worksheets", "sheet") | ("xl", "workbook" | "styles" | "sharedStrings") => {
                "sheetData"
            }
            ("ppt", "presentation")
            | ("ppt/slides", "slide")
            | ("ppt/slideLayouts", "slideLayout") => "sld",
            ("ppt/notesSlides", "notesSlide") => "notes",
            ("xl/theme" | "ppt/theme", "theme") => "theme",
            ("xl/tables", "table") => "table",
            ("xl/drawings", "drawing") => "drawing",
            _ if path == "[Content_Types].xml" || path.ends_with(".rels") => "package",
            _ => "unknown",
        };
        if key == "unknown" {
            self.other = true;
            if self.unknown.len() < 8 {
                self.unknown.insert(
                    path.chars()
                        .filter(|c| {
                            !c.is_control()
                                && !matches!(*c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                        })
                        .take(128)
                        .collect(),
                );
            }
        } else {
            self.classify(key);
        }
    }
    fn classify(&mut self, s: &str) {
        let feature = match s {
            "comments" | "comment" | "threadedComment" | "threadedComments" | "cmLst" | "cm" => {
                self.comments = true;
                return;
            }
            "conditionalFormatting" | "conditionalFormattings" | "cfRule" => {
                self.conditional = true;
                return;
            }
            "pivotTable"
            | "pivotTableDefinition"
            | "pivotCache"
            | "pivotCacheDefinition"
            | "pivotCacheRecords" => {
                self.pivot = true;
                return;
            }
            "dataValidation" | "dataValidations" => {
                self.validation = true;
                return;
            }
            "timing" | "anim" => {
                self.animations = true;
                return;
            }
            "transition" => {
                self.transitions = true;
                return;
            }
            "audio" | "audioFile" | "snd" => {
                self.audio = true;
                return;
            }
            "video" | "videoFile" => ("video", "الفيديو"),
            "chart" | "chartSpace" => ("charts", "المخططات"),
            "custShow" | "custShowLst" => ("custom shows", "العروض المخصصة"),
            "section" | "sectionLst" => ("sections", "الأقسام"),
            "sparkline" | "sparklineGroup" | "sparklineGroups" => {
                ("sparklines", "المخططات المصغرة")
            }
            "slicer" | "slicerCache" | "slicerList" => ("slicers", "عناصر تصفية البيانات"),
            "customXml" | "customXmlProps" => ("custom XML", "بيانات XML المخصصة"),
            "diagramData" | "relIds" => ("SmartArt diagrams", "رسومات SmartArt"),
            "slideMaster" | "sldMaster" | "notesMaster" | "handoutMaster" => {
                ("masters", "الشرائح الرئيسية")
            }
            "externalLink" | "externalReference" | "externalLinkPath" => {
                ("external links", "الروابط الخارجية")
            }
            "image" | "pic" => ("pictures", "الصور"),
            "vbaProject" => ("macros", "وحدات الماكرو"),
            "embedded" => ("embedded files", "الملفات المضمنة"),
            "printSettings" => ("print settings", "إعدادات الطباعة"),
            "connections" => ("data connections", "اتصالات البيانات"),
            "properties" => ("document properties", "خصائص الملف"),
            "sheetData" => ("workbook data or formatting", "بيانات المصنف أو تنسيقه"),
            "sld" => ("slide layout or formatting", "تخطيط الشرائح أو تنسيقها"),
            "theme" => ("themes", "النُسق"),
            "notes" => ("speaker notes", "ملاحظات المحاضر"),
            "table" => ("tables", "الجداول"),
            "drawing" => ("drawings", "الرسومات"),
            "package" => (
                "file relationships or part types",
                "روابط أجزاء الملف أو أنواعها",
            ),
            _ => return,
        };
        self.features.insert(feature);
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
                self.other && self.unknown.is_empty(),
                "unreadable file parts",
                "أجزاء تعذرت قراءتها",
            ),
        ] {
            if lost {
                names.push(if rtl { ar } else { en });
            }
        }
        // Relationships and types always follow a change that is named already.
        let package = "file relationships or part types";
        let alone = names.is_empty() && self.unknown.is_empty() && self.features.len() == 1;
        for (en, ar) in self.features.iter().filter(|f| alone || f.0 != package) {
            names.push(if rtl { *ar } else { *en });
        }
        let details: Vec<_> = self
            .unknown
            .iter()
            .map(|name| {
                if rtl {
                    format!("محتوى آخر في \u{2068}{name}\u{2069}")
                } else {
                    format!("other content in {name}")
                }
            })
            .collect();
        names.extend(details.iter().map(String::as_str));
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
    fn serialization_only_changes() {
        let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetView/><sheetData/></worksheet>"#;
        let pretty = sheet
            .replace("<sheetView/>", "<sheetView>\n</sheetView>")
            .replace("<sheetData/>", "<sheetData>\n</sheetData>");
        assert!(same_xml(sheet.as_bytes(), pretty.as_bytes()));
        let input = archive("<s b='2' a='1'>\n  <t> </t>\n</s>");
        let output = archive("<s a='1' b='2'><t> </t></s>");
        assert!(
            Loss::inspect(&input, Some(&output))
                .warning(false)
                .is_empty()
        );
        for xml in [
            "<s a='1' b='2'><t/></s>",
            "<s a='1' b='2'><t> </t><!--note--></s>",
            "<s xmlns='urn:other' a='1' b='2'><t> </t></s>",
        ] {
            assert!(Loss::inspect(&input, Some(&archive(xml))).other);
        }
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
    fn parts_office_makes_again_are_no_loss() {
        let file = |name: &str| {
            let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
            w.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"<calcChain/>").unwrap();
            w.finish().unwrap().into_inner()
        };
        let empty = zip::ZipWriter::new(Cursor::new(Vec::new()))
            .finish()
            .unwrap()
            .into_inner();
        for (name, lost) in [
            ("xl/calcChain.xml", false),
            ("docProps/thumbnail.jpeg", false),
            ("[Content_Types].xml", true),
            ("xl/connections.xml", true),
        ] {
            let warning = Loss::inspect(&file(name), Some(&empty)).warning(false);
            assert_eq!(!warning.is_empty(), lost, "{name}: {warning}");
        }
    }
    #[test]
    fn exact_names_and_prefixes() {
        assert!(same_xml(
            b"<p:s xmlns:p='u' p:a='1'/>",
            b"<r:s xmlns:r='u' r:a='1'/>"
        ));
        let loss = Loss::inspect(
            &archive("<style pivotTables='0'><pivotTables/><mycomment/></style>"),
            None,
        );
        assert!(!loss.pivot && !loss.comments);
        assert!(loss.warning(true).contains("sheet.xml"));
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
    fn names_package_features_in_both_languages() {
        let mut loss = Loss::default();
        for path in [
            "ppt/media/movie.mp4",
            "ppt/charts/chart1.xml",
            "xl/slicers/slicer1.xml",
            "customXml/item1.xml",
            "ppt/diagrams/data1.xml",
            "ppt/slideMasters/slideMaster1.xml",
            "xl/externalLinks/externalLink1.xml",
        ] {
            loss.classify_part(path);
        }
        for tag in ["sparklineGroups", "custShowLst", "sectionLst"] {
            loss.classify(tag);
        }
        for word in [
            "video",
            "charts",
            "custom shows",
            "sections",
            "sparklines",
            "slicers",
            "custom XML",
            "SmartArt",
            "masters",
            "external links",
        ] {
            assert!(loss.warning(false).contains(word), "{word}");
        }
        for word in [
            "الفيديو",
            "المخططات",
            "العروض المخصصة",
            "الأقسام",
            "المصغرة",
            "تصفية",
            "XML",
            "SmartArt",
            "الرئيسية",
            "الخارجية",
        ] {
            assert!(loss.warning(true).contains(word), "{word}");
        }
        assert!(!loss.other);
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
