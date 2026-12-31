use super::*;

fn docx(body: &str) -> Result<Vec<u8>> {
    let mut package = Package::open(&sample()?)?;
    package.put(
        PART,
        format!("{XML_DECL}<w:document xmlns:w=\"{W}\"><w:body>{body}</w:body></w:document>"),
    );
    package.finish()
}

#[test]
fn fixed_height_is_reported_and_never_reflowed_silently() -> Result<()> {
    let src = docx(
        r#"<w:tbl><w:tblGrid><w:gridCol/></w:tblGrid>
        <w:tr><w:trPr><w:trHeight w:val="453" w:hRule="exact"/></w:trPr><w:tc><w:p><w:r><w:t>原值</w:t></w:r></w:p></w:tc></w:tr>
        <w:tr><w:trPr><w:trHeight w:val="453" w:hRule="atLeast"/></w:trPr><w:tc><w:p><w:r><w:t>原值</w:t></w:r></w:p></w:tc></w:tr>
        </w:tbl>"#,
    )?;
    let changes = [edit(1, "原值", "一段比原文更长的文字", false)];
    let output = apply(&src, &changes)?;
    verify(&src, &output, &changes)?;
    for data in [&src, &output] {
        let values = blocks(data)?;
        assert_eq!(values[0]["fixed_row_height"], true);
        assert!(values[1].get("fixed_row_height").is_none());
        assert_eq!(values[1]["text"], "原值");
    }
    Ok(())
}

fn edit(paragraph: usize, target: &str, replacement: &str, all: bool) -> Value {
    json!({"paragraph":paragraph,"target":target,"replacement":replacement,"all":all})
}

fn merge(paragraph: usize, target: &str, next: &str, replacement: &str) -> Value {
    json!({"paragraph":paragraph,"target":target,"merge_next":next,"replacement":replacement})
}

#[test]
fn table_coordinates_and_replacements_follow_logical_grid() -> Result<()> {
    let before = docx(
        r#"
      <w:p><w:r><w:t>标题</w:t></w:r></w:p>
      <w:tbl>
        <w:tblPr><w:tblBorders><w:top w:val="single" w:sz="8"/></w:tblBorders></w:tblPr>
        <w:tblGrid><w:gridCol/><w:gridCol/><w:gridCol/><w:gridCol/></w:tblGrid>
        <w:tr>
          <w:trPr><w:gridBefore w:val="1"/></w:trPr>
          <w:tc>
            <w:tcPr><w:gridSpan w:val="2"/><w:vMerge w:val="restart"/><w:tcBorders><w:bottom w:val="single"/></w:tcBorders></w:tcPr>
            <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>重</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>复值</w:t></w:r></w:p>
            <w:p><w:r><w:t>重复值/重复值</w:t></w:r></w:p>
          </w:tc>
          <w:tc><w:p><w:r><w:t>相同</w:t></w:r></w:p></w:tc>
        </w:tr>
        <w:tr>
          <w:trPr><w:gridBefore w:val="1"/></w:trPr>
          <w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge/></w:tcPr><w:p><w:r><w:t>延续格</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>相同</w:t></w:r></w:p></w:tc>
        </w:tr>
        <w:tr>
          <w:trPr><w:gridAfter w:val="1"/></w:trPr>
          <w:tc><w:p><w:r><w:t>左</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>重复值</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>中</w:t></w:r></w:p></w:tc>
        </w:tr>
      </w:tbl>
      <w:p><w:r><w:t>末尾</w:t></w:r></w:p>
    "#,
    )?;
    let original = inspect(&before)?;
    let catalog = blocks(&before)?;
    let ids = [
        "p1", "t1r1c2p1", "t1r1c2p2", "t1r1c4p1", "t1r2c2p1", "t1r2c4p1", "t1r3c1p1", "t1r3c2p1",
        "t1r3c3p1", "p10",
    ];
    assert_eq!(catalog.len(), ids.len());
    for (index, block) in catalog.iter().enumerate() {
        assert_eq!(block["id"], ids[index]);
        assert_eq!(block["paragraph"], json!(index + 1));
        assert_eq!(block["text"], original[index]);
        assert_eq!(block["editable"], json!(index != 4));
    }
    assert_eq!(catalog[1]["span"], 2);
    assert_eq!(catalog[2]["cell_paragraph"], 2);
    assert!(apply(&before, &[edit(5, "延续格", "误改", false)]).is_err());
    assert!(apply(&before, &[edit(3, "重复值", "误改", false)]).is_err());
    assert!(apply(&before, &[edit(6, "重复值", "误改", false)]).is_err());
    let edits = [
        edit(2, "重复值", "首选", false),
        edit(3, "重复值", "替代", true),
        edit(6, "相同", "指定", false),
    ];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    assert_eq!(
        inspect(&after)?,
        [
            "标题",
            "首选",
            "替代/替代",
            "相同",
            "延续格",
            "指定",
            "左",
            "重复值",
            "中",
            "末尾"
        ]
    );
    let source = Package::open(&before)?;
    let candidate = Package::open(&after)?;
    let expected_xml = source
        .xml(PART)?
        .replace("<w:t>重</w:t>", "<w:t>首选</w:t>")
        .replace("<w:t>复值</w:t>", "<w:t></w:t>")
        .replace("<w:t>重复值/重复值</w:t>", "<w:t>替代/替代</w:t>");
    let second_match = expected_xml.rfind("<w:t>相同</w:t>").unwrap();
    let expected_xml = replace_ranges(
        &expected_xml,
        vec![(
            second_match..second_match + "<w:t>相同</w:t>".len(),
            "<w:t>指定</w:t>".into(),
        )],
    )?;
    assert_eq!(candidate.xml(PART)?, expected_xml);
    assert_eq!(
        blocks(&after)?
            .iter()
            .map(|block| block["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        ids
    );
    for (part, old, changed) in [
        (PART, "w:sz=\"8\"", "w:sz=\"12\""),
        (PART, "<w:vMerge/>", "<w:vMerge w:val=\"restart\"/>"),
        (PART, "<w:rPr><w:i/></w:rPr>", "<w:rPr><w:b/></w:rPr>"),
        (PART, "<w:tblGrid>", "<w:tblGrid><w:gridCol/>"),
        ("word/styles.xml", "宋体", "黑体"),
    ] {
        let mut tampered = Package::open(&after)?;
        let original = tampered.xml(part)?;
        let new = original.replace(old, changed);
        assert_ne!(original, new);
        tampered.put(part, new);
        assert!(verify(&before, &tampered.finish()?, &edits).is_err());
    }
    assert!(verify(&before, &after, &[edit(8, "重复值", "首选", false)]).is_err());
    Ok(())
}

const SINGLE_CELL: &str = "<w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>后格</w:t></w:r></w:p></w:tc></w:tr></w:tbl>";

#[test]
fn ambiguous_grid_is_read_only_and_does_not_shift_later_tables() -> Result<()> {
    for invalid in [
        "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>原文</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        "<w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc><w:tcPr><w:gridSpan w:val=\"2\"/></w:tcPr><w:p><w:r><w:t>原文</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        "<w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>原文</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        "<w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p><w:r><w:t>原文</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        "<w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc><w:tcPr><w:hMerge w:val=\"restart\"/></w:tcPr><w:p><w:r><w:t>原文</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        "<w:sdt><w:sdtContent><w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>原文</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:sdtContent></w:sdt>",
    ] {
        let before = docx(&format!("{invalid}{SINGLE_CELL}"))?;
        let catalog = blocks(&before)?;
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0]["id"], "p1");
        assert_eq!(catalog[0]["editable"], false);
        assert!(catalog[0]["reason"].is_string());
        assert_eq!(catalog[1]["id"], "t2r1c1p1");
        assert_eq!(catalog[1]["editable"], true);
        assert!(apply(&before, &[edit(1, "原文", "误改", false)]).is_err());
        let edits = [edit(2, "后格", "正确", false)];
        let after = apply(&before, &edits)?;
        verify(&before, &after, &edits)?;
    }
    Ok(())
}

#[test]
fn nested_cell_is_read_only_and_outer_table_position_is_stable() -> Result<()> {
    let before = docx(&format!(
        r#"<w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid>
        <w:tr><w:tc><w:p><w:r><w:t>外一</w:t></w:r></w:p>{SINGLE_CELL}<w:p><w:r><w:t>外二</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>邻格</w:t></w:r></w:p></w:tc></w:tr></w:tbl>{SINGLE_CELL}"#
    ))?;
    let catalog = blocks(&before)?;
    for (i, (id, editable)) in [
        ("t1r1c1p1", false),
        ("p2", false),
        ("t1r1c1p2", false),
        ("t1r1c2p1", true),
        ("t2r1c1p1", true),
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(catalog[i]["id"], *id);
        assert_eq!(catalog[i]["editable"], *editable);
    }
    for (index, old) in [(1, "外一"), (2, "后格"), (3, "外二")] {
        assert!(apply(&before, &[edit(index, old, "改", false)]).is_err());
    }
    let edits = [edit(4, "邻格", "邻格新", false)];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)
}

#[test]
fn protects_field_comment_and_revised_table_paragraphs() -> Result<()> {
    let before = docx(
        r#"
        <w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid>
        <w:tr><w:tc><w:p><w:r><w:fldChar w:fldCharType="begin"/></w:r></w:p><w:p><w:r><w:t>域内</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>域末</w:t><w:fldChar w:fldCharType="end"/></w:r></w:p></w:tc></w:tr>
        <w:tr><w:tc><w:p><w:commentRangeStart w:id="1"/><w:r><w:t>批注</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>标记</w:t></w:r><w:commentRangeEnd w:id="1"/></w:p></w:tc></w:tr>
        <w:tr><w:tc><w:p><w:ins><w:r><w:t>修订</w:t></w:r></w:ins></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>图片</w:t><w:drawing/></w:r></w:p></w:tc></w:tr>
        <w:tr><w:tc><w:p><w:r><w:t>安全</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>原样</w:t></w:r></w:p></w:tc></w:tr>
        </w:tbl>"#,
    )?;
    let catalog = blocks(&before)?;
    assert!(catalog[..7].iter().all(|block| block["editable"] == false));
    assert!(catalog[7..].iter().all(|block| block["editable"] == true));
    for (index, target) in [
        (2, "域内"),
        (3, "域末"),
        (4, "批注"),
        (5, "标记"),
        (6, "修订"),
        (7, "图片"),
    ] {
        assert!(apply(&before, &[edit(index, target, "改", false)]).is_err());
    }
    let edits = [edit(8, "安全", "新值", false)];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)
}

#[test]
fn merge_only_within_same_safe_cell() -> Result<()> {
    let before = docx(
        r#"
      <w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid>
      <w:tr><w:tc><w:p><w:r><w:t>甲</w:t></w:r></w:p><w:p><w:r><w:t>乙</w:t></w:r></w:p></w:tc>
      <w:tc><w:p><w:r><w:t>丙</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
      <w:p><w:r><w:t>丁</w:t></w:r></w:p>"#,
    )?;
    for edit in [merge(2, "乙", "丙", "乙丙"), merge(3, "丙", "丁", "丙丁")] {
        assert!(apply(&before, &[edit]).is_err());
    }
    let edits = [merge(1, "甲", "乙", "甲乙"), edit(3, "丙", "丙新", false)];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    assert_eq!(inspect(&after)?, ["甲乙", "丙新", "丁"]);
    Ok(())
}

#[test]
fn wrong_vertical_span_and_drawing_tables_cannot_shift_main_coordinates() -> Result<()> {
    let invalid = r#"<w:tbl><w:tblGrid><w:gridCol/><w:gridCol/></w:tblGrid>
      <w:tr><w:tc><w:tcPr><w:gridSpan w:val="2"/><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>实体</w:t></w:r></w:p></w:tc></w:tr>
      <w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc><w:tc><w:p/></w:tc></w:tr></w:tbl>"#;
    let before = docx(&format!(
        "<w:p><w:r><w:drawing><w:txbxContent>{SINGLE_CELL}</w:txbxContent></w:drawing></w:r></w:p>{invalid}{SINGLE_CELL}"
    ))?;
    let catalog = blocks(&before)?;
    assert_eq!(catalog[1]["id"], "p2");
    assert_eq!(catalog[1]["editable"], false);
    assert_eq!(catalog[2]["id"], "p3");
    assert_eq!(catalog[2]["editable"], false);
    assert_eq!(catalog[5]["id"], "t2r1c1p1");
    assert_eq!(catalog[5]["editable"], true);
    assert!(apply(&before, &[edit(3, "实体", "误改", false)]).is_err());
    Ok(())
}

fn fill(paragraph: usize, value: &str) -> Value {
    json!({"paragraph":paragraph,"target":"","replacement":value,"all":false,"fill_empty":true})
}

#[test]
fn fill_empty_slots_retains_markup_and_run_formatting() -> Result<()> {
    let before = docx(
        r#"
      <w:p w:rsidR="00000001"/>
      <w:p><w:pPr><w:jc w:val="center"/></w:pPr></w:p>
      <w:tbl><w:tblPr><w:tblBorders><w:top w:val="single"/></w:tblBorders></w:tblPr>
      <w:tblGrid><w:gridCol/><w:gridCol/><w:gridCol/></w:tblGrid>
      <w:tr>
        <w:tc><w:p><w:r><w:rPr><w:b/></w:rPr><w:t/></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:rPr><w:i/></w:rPr></w:r></w:p></w:tc>
        <w:tc><w:p><w:r w:rsidR="00000002"/></w:p></w:tc>
      </w:tr><w:tr>
        <w:tc><w:p><w:r><w:t></w:t></w:r></w:p></w:tc>
        <w:tc><w:p/></w:tc>
        <w:tc><w:p/></w:tc>
      </w:tr></w:tbl>
      <w:p><w:r><w:t>原有</w:t></w:r></w:p>
    "#,
    )?;
    let catalog = blocks(&before)?;
    assert!(catalog.iter().all(|block| block["editable"] == true));
    assert_eq!(catalog[2]["id"], "t1r1c1p1");
    assert_eq!(catalog[6]["id"], "t1r2c2p1");
    let edits = [
        fill(1, "文首"),
        fill(2, "居中"),
        fill(3, " 甲<&> "),
        fill(4, "乙"),
        fill(5, "丙"),
        fill(6, "丁"),
        fill(7, "戊"),
        edit(9, "原有", "原有新", false),
    ];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    assert_eq!(
        inspect(&after)?,
        [
            "文首",
            "居中",
            " 甲<&> ",
            "乙",
            "丙",
            "丁",
            "戊",
            "",
            "原有新"
        ]
    );
    let source = Package::open(&before)?;
    let candidate = Package::open(&after)?;
    let expected = source
        .xml(PART)?
        .replace(
            r#"<w:p w:rsidR="00000001"/>"#,
            r#"<w:p w:rsidR="00000001"><w:r><w:t>文首</w:t></w:r></w:p>"#,
        )
        .replace(
            r#"<w:pPr><w:jc w:val="center"/></w:pPr></w:p>"#,
            r#"<w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>居中</w:t></w:r></w:p>"#,
        )
        .replace(
            "<w:t/>",
            r#"<w:t xml:space="preserve"> 甲&lt;&amp;&gt; </w:t>"#,
        )
        .replace(
            "<w:rPr><w:i/></w:rPr></w:r>",
            "<w:rPr><w:i/></w:rPr><w:t>乙</w:t></w:r>",
        )
        .replace(
            r#"<w:r w:rsidR="00000002"/>"#,
            r#"<w:r w:rsidR="00000002"><w:t>丙</w:t></w:r>"#,
        )
        .replace("<w:t></w:t>", "<w:t>丁</w:t>")
        .replacen(
            "<w:tc><w:p/></w:tc>",
            "<w:tc><w:p><w:r><w:t>戊</w:t></w:r></w:p></w:tc>",
            1,
        )
        .replace("<w:t>原有</w:t>", "<w:t>原有新</w:t>");
    assert_eq!(candidate.xml(PART)?, expected);
    for (part, old, new) in [
        (PART, "<w:rPr><w:b/></w:rPr>", "<w:rPr><w:i/></w:rPr>"),
        (
            PART,
            "<w:top w:val=\"single\"/>",
            "<w:top w:val=\"double\"/>",
        ),
        (
            PART,
            "<w:tc><w:p/></w:tc>",
            "<w:tc><w:p><w:r><w:t/></w:r></w:p></w:tc>",
        ),
        ("word/styles.xml", "宋体", "黑体"),
    ] {
        let mut tampered = Package::open(&after)?;
        let old_xml = tampered.xml(part)?;
        let changed = old_xml.replace(old, new);
        assert_ne!(old_xml, changed);
        tampered.put(part, changed);
        assert!(verify(&before, &tampered.finish()?, &edits).is_err());
    }
    Ok(())
}

#[test]
fn empty_fill_uses_original_qualified_names_and_namespace_scopes() -> Result<()> {
    let before = docx(&format!(
        r#"<x:p xmlns:x="{W}" x:rsidR="00000001" />
          <p xmlns="{W}"><pPr><jc w:val="center"/></pPr></p>
          <w:p><q:r xmlns:q="{W}"><q:rPr><q:b/></q:rPr><q:t xml:space='preserve' /></q:r></w:p>
          <w:p><w:r xmlns:z="{W}"><z:rPr><z:i/></z:rPr></w:r></w:p>"#
    ))?;
    let edits = [fill(1, "甲"), fill(2, "乙"), fill(3, " 丙 "), fill(4, "丁")];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    let candidate = Package::open(&after)?;
    let xml = candidate.xml(PART)?;
    assert!(xml.contains(r#"x:rsidR="00000001" ><x:r><x:t>甲</x:t></x:r></x:p>"#));
    assert!(xml.contains("<pPr><jc w:val=\"center\"/></pPr><r><t>乙</t></r></p>"));
    assert!(xml.contains("<q:t xml:space='preserve' > 丙 </q:t>"));
    assert!(xml.contains("<z:rPr><z:i/></z:rPr><w:t>丁</w:t></w:r>"));
    Ok(())
}

#[test]
fn empty_fill_requires_exact_explicit_single_empty_target() -> Result<()> {
    let before = docx("<w:p/><w:p><w:r><w:t xml:space=\"preserve\"> </w:t></w:r></w:p><w:p><w:r><w:t>原文</w:t></w:r></w:p>")?;
    for edits in [
        vec![edit(1, "", "误填", false)],
        vec![
            json!({"paragraph":1,"target":"","replacement":"误填","all":false,"fill_empty":false}),
        ],
        vec![json!({"paragraph":1,"target":"","replacement":"误填","fill_empty":true})],
        vec![json!({"paragraph":1,"target":"","replacement":"误填","all":true,"fill_empty":true})],
        vec![
            json!({"paragraph":1,"target":"","replacement":"误填","all":false,"fill_empty":"true"}),
        ],
        vec![
            json!({"paragraph":1,"target":"","replacement":"误填","all":false,"fill_empty":true,"merge_next":" "}),
        ],
        vec![
            json!({"paragraph":3,"target":"原文","replacement":"误填","all":false,"fill_empty":true}),
        ],
        vec![fill(1, "")],
        vec![fill(1, "换\n行")],
        vec![fill(1, "甲"), fill(1, "乙")],
        vec![fill(2, "覆盖空格")],
        vec![fill(3, "覆盖原文")],
        vec![fill(4, "越界")],
    ] {
        assert!(apply(&before, &edits).is_err(), "{edits:?}");
    }
    let edits = [fill(1, "明确填入")];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    assert!(verify(&before, &after, &[fill(1, "其他值")]).is_err());
    assert!(verify(&before, &after, &[edit(1, "", "明确填入", false)]).is_err());
    Ok(())
}

#[test]
fn refuses_filling_protected_continuation_and_complex_empty_paragraphs() -> Result<()> {
    let before = docx(
        r#"
      <w:tbl><w:tblGrid><w:gridCol/></w:tblGrid>
        <w:tr><w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p/></w:tc></w:tr>
        <w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc></w:tr>
      </w:tbl>
      <w:p><w:bookmarkStart w:id="1" w:name="ref"/><w:bookmarkEnd w:id="1"/></w:p>
      <w:p><w:ins><w:r><w:t/></w:r></w:ins></w:p>
      <w:p><w:r><w:fldChar w:fldCharType="begin"/><w:fldChar w:fldCharType="end"/></w:r></w:p>
      <w:p><w:r><w:drawing/></w:r></w:p>
      <w:p><w:proofErr w:type="spellStart"/><w:r><w:t/></w:r><w:proofErr w:type="spellEnd"/></w:p>
      <w:p><w:pPr/><w:pPr/></w:p>
    "#,
    )?;
    let catalog = blocks(&before)?;
    assert_eq!(catalog[0]["editable"], true);
    assert!(catalog[1..].iter().all(|block| block["editable"] == false));
    for index in 2..=catalog.len() {
        assert!(apply(&before, &[fill(index, "误填")]).is_err(), "{index}");
    }
    let edits = [fill(1, "合并实体")];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    Ok(())
}

#[test]
fn whole_cell_replacement_retains_name_and_unmodified_run_styles() -> Result<()> {
    let before = docx(
        r#"
      <w:tbl><w:tblGrid><w:gridCol/></w:tblGrid><w:tr><w:tc>
      <w:p w:rsidR="00000001">
        <w:r><w:t>负责人：</w:t></w:r>
        <w:r><w:rPr><w:b/><w:color w:val="123456"/></w:rPr><w:t>张三</w:t></w:r>
        <w:r><w:t>（项目组）</w:t></w:r>
      </w:p></w:tc></w:tr></w:tbl>"#,
    )?;
    let edits = [edit(
        1,
        "负责人：张三（项目组）",
        "负责人：李四（项目组）",
        false,
    )];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    let source = Package::open(&before)?;
    let candidate = Package::open(&after)?;
    assert_eq!(
        candidate.xml(PART)?,
        source
            .xml(PART)?
            .replace("<w:t>张三</w:t>", "<w:t>李四</w:t>")
    );
    Ok(())
}

#[test]
fn single_replacement_retains_interleaved_unchanged_styled_runs() -> Result<()> {
    let before = docx(
        r#"
      <w:p><w:r><w:t>甲：</w:t></w:r>
        <w:r><w:rPr><w:b/></w:rPr><w:t>张三</w:t></w:r>
        <w:r><w:rPr><w:i/></w:rPr><w:t>；部门：</w:t></w:r>
        <w:r><w:rPr><w:u w:val="single"/></w:rPr><w:t>技术组</w:t></w:r>
        <w:r><w:t>。🌰</w:t></w:r>
      </w:p>"#,
    )?;
    let edits = [edit(
        1,
        "甲：张三；部门：技术组。🌰",
        "甲：李四；部门：产品组。🌰",
        false,
    )];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    let source = Package::open(&before)?;
    let candidate = Package::open(&after)?;
    assert_eq!(
        candidate.xml(PART)?,
        source
            .xml(PART)?
            .replace("<w:t>张三</w:t>", "<w:t>李四</w:t>")
            .replace("<w:t>技术组</w:t>", "<w:t>产品组</w:t>")
    );
    Ok(())
}

#[test]
fn unicode_insertions_respect_original_target_edges_and_run_boundaries() -> Result<()> {
    let before = docx(
        r#"
      <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>甲🌰</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>乙</w:t></w:r></w:p>
      <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>丙🌰</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>丁</w:t></w:r></w:p>
      <w:p><w:r><w:t>戊🌰</w:t></w:r><w:r><w:t>己</w:t></w:r></w:p>
      <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>庚🌰字</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>辛</w:t></w:r></w:p>
      <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>壬🌰</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>癸</w:t></w:r></w:p>"#,
    )?;
    let edits = [
        edit(1, "甲🌰乙", "新甲🌰乙", false),
        edit(2, "丙🌰丁", "丙🌰丁新", false),
        edit(3, "戊🌰己", "戊🌰新己", false),
        edit(4, "庚🌰字辛", "庚🌰新字辛", false),
        edit(5, "壬🌰", "壬🌰新", false),
        edit(5, "癸", "又癸", false),
    ];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    let source = Package::open(&before)?;
    let candidate = Package::open(&after)?;
    assert_eq!(
        candidate.xml(PART)?,
        source
            .xml(PART)?
            .replace("<w:t>甲🌰</w:t>", "<w:t>新甲🌰</w:t>")
            .replace("<w:t>丁</w:t>", "<w:t>丁新</w:t>")
            .replace("<w:t>戊🌰</w:t>", "<w:t>戊🌰新</w:t>")
            .replace("<w:t>庚🌰字</w:t>", "<w:t>庚🌰新字</w:t>")
            .replace("<w:t>壬🌰</w:t>", "<w:t>壬🌰新</w:t>")
            .replace("<w:t>癸</w:t>", "<w:t>又癸</w:t>")
    );
    assert!(apply(&before, &[edit(1, "甲🌰乙", "甲🌰新乙", false)])
        .unwrap_err()
        .to_string()
        .contains("原有格式"));
    Ok(())
}

#[test]
fn refuses_ambiguous_repeated_fragments_of_different_styles() -> Result<()> {
    let before = docx(
        r#"
      <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>甲</w:t></w:r><w:r><w:rPr><w:i/></w:rPr><w:t>甲</w:t></w:r></w:p>
      <w:p><w:r><w:t>起</w:t></w:r>
        <w:r><w:rPr><w:b/></w:rPr><w:t>甲乙</w:t></w:r>
        <w:r><w:rPr><w:i/></w:rPr><w:t>甲丙</w:t></w:r>
        <w:r><w:t>止</w:t></w:r></w:p>
      <w:p><w:r><w:t>甲</w:t></w:r><w:r><w:t>甲</w:t></w:r></w:p>"#,
    )?;
    for edits in [
        [edit(1, "甲甲", "甲", false)],
        [edit(2, "起甲乙甲丙止", "起丁甲戊止", false)],
    ] {
        let error = apply(&before, &edits).unwrap_err();
        assert!(format!("{error:#}").contains("缩小到具体的原文片段"));
    }
    let edits = [edit(3, "甲甲", "甲", false)];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    assert_eq!(inspect(&after)?[2], "甲");
    Ok(())
}

#[test]
fn long_unchanged_edges_are_trimmed_and_large_actual_diffs_are_bounded() -> Result<()> {
    let left = "a".repeat(3300);
    let right = "b".repeat(3300);
    let before = docx(&format!(
        "<w:p><w:r><w:t>{left}</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>原名</w:t></w:r><w:r><w:t>{right}</w:t></w:r></w:p>"
    ))?;
    let edits = [edit(
        1,
        &format!("{left}原名{right}"),
        &format!("{left}新名{right}"),
        false,
    )];
    let after = apply(&before, &edits)?;
    verify(&before, &after, &edits)?;
    let source = Package::open(&before)?;
    let candidate = Package::open(&after)?;
    assert_eq!(
        candidate.xml(PART)?,
        source
            .xml(PART)?
            .replace("<w:t>原名</w:t>", "<w:t>新名</w:t>")
    );

    let left = "a".repeat(1500);
    let right = "b".repeat(1500);
    let before = docx(&format!(
        "<w:p><w:r><w:t>{left}</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>{right}</w:t></w:r></w:p>"
    ))?;
    let error = apply(
        &before,
        &[edit(1, &format!("{left}{right}"), &"c".repeat(3000), false)],
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("拆成更小的原文片段"));
    Ok(())
}
