use super::package::*;
use anyhow::{ensure, Context, Result};
use roxmltree::Node;
use serde_json::{json, Value};

const P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const PRESENTATION: &str = "ppt/presentation.xml";

fn slide_paths(package: &Package) -> Result<Vec<String>> {
    let doc = parse(package.xml(PRESENTATION)?)?;
    ensure!(
        ns_tag(doc.root_element(), P, "presentation"),
        "unsupported PPTX presentation"
    );
    let rels = package.relationships(PRESENTATION)?;
    doc.descendants()
        .filter(|node| ns_tag(*node, P, "sldId"))
        .map(|slide| {
            let id = slide
                .attribute((REL_NS, "id"))
                .context("missing slide relationship")?;
            let path = rels.get(id).context("slide relationship does not exist")?;
            ensure!(path.starts_with("ppt/slides/"), "unsupported slide path");
            Ok(path.clone())
        })
        .collect()
}

fn paragraphs<'a, 'input>(doc: &'a roxmltree::Document<'input>) -> Vec<Node<'a, 'input>> {
    doc.descendants()
        .filter(|node| ns_tag(*node, A, "p"))
        .collect()
}

fn text_nodes<'a, 'input>(paragraph: Node<'a, 'input>) -> Vec<Node<'a, 'input>> {
    paragraph
        .descendants()
        .filter(|node| {
            ns_tag(*node, A, "t")
                && node.ancestors().find(|parent| ns_tag(*parent, A, "p")) == Some(paragraph)
        })
        .collect()
}

fn text(paragraph: Node<'_, '_>) -> String {
    paragraph
        .descendants()
        .filter(|node| {
            node.is_element()
                && node.ancestors().find(|parent| ns_tag(*parent, A, "p")) == Some(paragraph)
        })
        .filter_map(|node| {
            if ns_tag(node, A, "t") {
                node.text()
            } else if ns_tag(node, A, "br") {
                Some("\n")
            } else {
                None
            }
        })
        .collect()
}

pub fn read(package: &Package) -> Result<Value> {
    let mut slides = Vec::new();
    for (i, path) in slide_paths(package)?.iter().enumerate() {
        let doc = parse(package.xml(path)?)?;
        let paragraphs: Vec<_> = paragraphs(&doc)
            .iter()
            .enumerate()
            .map(|(p, node)| json!({"paragraph":p+1,"text":text(*node)}))
            .collect();
        slides.push(json!({"slide":i+1,"paragraphs":paragraphs}));
    }
    Ok(json!({"format":"pptx","slides":slides}))
}

pub fn edit(package: &mut Package, edits: &[Value]) -> Result<()> {
    let paths = slide_paths(package)?;
    for edit in edits {
        let slide = edit["slide"]
            .as_u64()
            .context("PPTX edit requires slide number")?;
        ensure!(slide > 0, "slide number is one based");
        let path = paths
            .get(usize::try_from(slide - 1)?)
            .context("slide not found")?;
        let target = edit["target"]
            .as_str()
            .context("PPTX edit requires target")?;
        let replacement = edit["replacement"]
            .as_str()
            .context("PPTX edit requires replacement")?;
        ensure!(!target.is_empty(), "PPTX target cannot be empty");
        let xml = package.xml(path)?;
        let doc = parse(xml)?;
        let selected: Vec<_> = paragraphs(&doc)
            .iter()
            .enumerate()
            .filter(|(i, node)| {
                edit["paragraph"]
                    .as_u64()
                    .is_none_or(|p| p == *i as u64 + 1)
                    && text(**node).contains(target)
            })
            .map(|(_, node)| *node)
            .collect();
        ensure!(
            selected.len() == 1,
            "PPTX edit must identify one paragraph, found {}",
            selected.len()
        );
        let nodes = text_nodes(selected[0]);
        let plain: String = nodes
            .iter()
            .map(|node| node.text().unwrap_or_default())
            .collect();
        ensure!(
            plain == text(selected[0]),
            "PPTX edit across a line break is unsupported"
        );
        package.put(path, paragraph_replace(xml, &nodes, target, replacement)?);
    }
    Ok(())
}

fn root(kind: &str) -> String {
    format!("{XML_DECL}<p:{kind} xmlns:p=\"{P}\" xmlns:a=\"{A}\" xmlns:r=\"{REL_NS}\">")
}
const GROUP:&str="<p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/><a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>";
const COLOR_MAP:&str="<p:clrMap accent1=\"accent1\" accent2=\"accent2\" accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" bg1=\"lt1\" bg2=\"lt2\" folHlink=\"folHlink\" hlink=\"hlink\" tx1=\"dk1\" tx2=\"dk2\"/>";

fn shape(
    id: usize,
    name: &str,
    geometry: [i64; 4],
    paragraphs: &[String],
    size: usize,
    bold: bool,
) -> String {
    let [x, y, cx, cy] = geometry;
    let mut body = String::new();
    for paragraph in paragraphs {
        body.push_str(&format!("<a:p><a:r><a:rPr lang=\"zh-CN\" sz=\"{size}\" b=\"{}\"><a:solidFill><a:srgbClr val=\"142B40\"/></a:solidFill><a:latin typeface=\"宋体\"/><a:ea typeface=\"宋体\"/><a:cs typeface=\"宋体\"/></a:rPr><a:t>{}</a:t></a:r><a:endParaRPr lang=\"zh-CN\" sz=\"{size}\"/></a:p>",u8::from(bold),escape(paragraph)));
    }
    if body.is_empty() {
        body.push_str("<a:p/>");
    }
    format!("<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{}\"/><p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:noFill/><a:ln><a:noFill/></a:ln></p:spPr><p:txBody><a:bodyPr wrap=\"square\"/><a:lstStyle/>{body}</p:txBody></p:sp>",escape(name))
}

fn theme() -> String {
    let mut colors = String::new();
    for (name, color) in [
        ("dk1", "000000"),
        ("lt1", "FFFFFF"),
        ("dk2", "142B40"),
        ("lt2", "F4F6F8"),
        ("accent1", "244061"),
        ("accent2", "5B9BD5"),
        ("accent3", "70AD47"),
        ("accent4", "ED7D31"),
        ("accent5", "8064A2"),
        ("accent6", "FFC000"),
        ("hlink", "0563C1"),
        ("folHlink", "954F72"),
    ] {
        colors.push_str(&format!(
            "<a:{name}><a:srgbClr val=\"{color}\"/></a:{name}>"
        ));
    }
    let font = "<a:latin typeface=\"宋体\"/><a:ea typeface=\"宋体\"/><a:cs typeface=\"宋体\"/>";
    let fill = "<a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill>";
    let line = format!("<a:ln w=\"9525\">{fill}<a:prstDash val=\"solid\"/></a:ln>");
    format!("{XML_DECL}<a:theme xmlns:a=\"{A}\" name=\"栗子\"><a:themeElements><a:clrScheme name=\"栗子\">{colors}</a:clrScheme><a:fontScheme name=\"宋体\"><a:majorFont>{font}</a:majorFont><a:minorFont>{font}</a:minorFont></a:fontScheme><a:fmtScheme name=\"Clean\"><a:fillStyleLst>{fill}{fill}{fill}</a:fillStyleLst><a:lnStyleLst>{line}{line}{line}</a:lnStyleLst><a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst><a:bgFillStyleLst>{fill}{fill}{fill}</a:bgFillStyleLst></a:fmtScheme></a:themeElements></a:theme>")
}

pub fn create(content: &Value) -> Result<Package> {
    let slides = content["slides"]
        .as_array()
        .context("PPTX content requires slides")?;
    ensure!(
        (1..=200).contains(&slides.len()),
        "PPTX requires 1-200 slides"
    );
    let mut package = Package::default();
    let mut overrides = vec![
        (PRESENTATION.to_string(), "presentationml.presentation.main"),
        (
            "ppt/slideMasters/slideMaster1.xml".into(),
            "presentationml.slideMaster",
        ),
        (
            "ppt/slideLayouts/slideLayout1.xml".into(),
            "presentationml.slideLayout",
        ),
        ("ppt/theme/theme1.xml".into(), "theme"),
    ];
    let mut rels = vec![(
        "rId1".to_string(),
        "slideMaster",
        "slideMasters/slideMaster1.xml".to_string(),
    )];
    let mut presentation = root("presentation");
    presentation.push_str("<p:sldMasterIdLst><p:sldMasterId id=\"2147483648\" r:id=\"rId1\"/></p:sldMasterIdLst><p:sldIdLst>");
    for (index, slide) in slides.iter().enumerate() {
        let n = index + 1;
        let title = slide["title"].as_str().context("slide requires title")?;
        let body = slide["body"]
            .as_array()
            .context("slide body requires paragraphs array")?;
        ensure!(body.len() <= 100, "too many paragraphs on one slide");
        let body: Vec<String> = body
            .iter()
            .map(|text| {
                text.as_str()
                    .map(str::to_owned)
                    .context("slide paragraph must be text")
            })
            .collect::<Result<_>>()?;
        let title_shape = shape(
            2,
            "Title",
            [650000, 450000, 10800000, 950000],
            &[title.to_string()],
            2800,
            true,
        );
        let body_shape = shape(
            3,
            "Body",
            [650000, 1550000, 10800000, 4800000],
            &body,
            1050,
            false,
        );
        let path = format!("ppt/slides/slide{n}.xml");
        package.put(&path,format!("{}<p:cSld><p:spTree>{GROUP}{title_shape}{body_shape}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>",root("sld")));
        package.put(
            &format!("ppt/slides/_rels/slide{n}.xml.rels"),
            relationships(&[("rId1", "slideLayout", "../slideLayouts/slideLayout1.xml")]),
        );
        overrides.push((path, "presentationml.slide"));
        rels.push((
            format!("rId{}", n + 1),
            "slide",
            format!("slides/slide{n}.xml"),
        ));
        presentation.push_str(&format!(
            "<p:sldId id=\"{}\" r:id=\"rId{}\"/>",
            255 + n,
            n + 1
        ));
    }
    presentation.push_str("</p:sldIdLst><p:sldSz cx=\"12192000\" cy=\"6858000\" type=\"screen16x9\"/><p:notesSz cx=\"6858000\" cy=\"9144000\"/></p:presentation>");
    package.put(PRESENTATION, presentation);
    package.put("ppt/slideMasters/slideMaster1.xml",format!("{}<p:cSld><p:spTree>{GROUP}</p:spTree></p:cSld>{COLOR_MAP}<p:sldLayoutIdLst><p:sldLayoutId id=\"2147483649\" r:id=\"rId1\"/></p:sldLayoutIdLst><p:txStyles><p:titleStyle/><p:bodyStyle/><p:otherStyle/></p:txStyles></p:sldMaster>",root("sldMaster")));
    package.put(
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        relationships(&[
            ("rId1", "slideLayout", "../slideLayouts/slideLayout1.xml"),
            ("rId2", "theme", "../theme/theme1.xml"),
        ]),
    );
    package.put("ppt/slideLayouts/slideLayout1.xml",format!("{}<p:cSld name=\"Blank\"><p:spTree>{GROUP}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sldLayout>",root("sldLayout")));
    package.put(
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        relationships(&[("rId1", "slideMaster", "../slideMasters/slideMaster1.xml")]),
    );
    package.put("ppt/theme/theme1.xml", theme());
    let overrides: Vec<_> = overrides
        .iter()
        .map(|(path, kind)| (path.as_str(), *kind))
        .collect();
    let rels: Vec<_> = rels
        .iter()
        .map(|(id, kind, path)| (id.as_str(), *kind, path.as_str()))
        .collect();
    package.put("[Content_Types].xml", content_types(&overrides));
    package.put(
        "_rels/.rels",
        relationships(&[("rId1", "officeDocument", PRESENTATION)]),
    );
    package.put("ppt/_rels/presentation.xml.rels", relationships(&rels));
    Ok(package)
}
