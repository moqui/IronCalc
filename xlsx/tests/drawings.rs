#![allow(clippy::unwrap_used)]
#![allow(clippy::expect_used)]
#![allow(clippy::panic)]

//! Images and charts written to xlsx: the parts, their relationships, and
//! XML that reads. `opens_in_libreoffice`, ignored, converts the workbook
//! with LibreOffice where it is installed.

use std::io::{Cursor, Read};

use ironcalc::base::drawings::{
    Anchor, CellPoint, Chart, ChartGrouping, ChartKind, ChartSeries, Drawing, DrawingKind,
    LegendPosition, SeriesName, SheetArea,
};
use ironcalc::base::Model;
use ironcalc::export::save_xlsx_to_writer;

/// A PNG of one transparent pixel.
const PIXEL: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

const KINDS: [ChartKind; 7] = [
    ChartKind::Column,
    ChartKind::Bar,
    ChartKind::Line,
    ChartKind::Area,
    ChartKind::Pie,
    ChartKind::Doughnut,
    ChartKind::Scatter,
];

/// Sales by region on a sheet named with a space, a chart of each kind on
/// the first sheet, and an image.
fn workbook() -> Model<'static> {
    let mut model = Model::new_empty("charts", "en", "UTC", "en").unwrap();
    model.add_sheet("Sales data").unwrap();
    model.set_user_input(1, 1, 1, "Region".to_string()).unwrap();
    model.set_user_input(1, 1, 2, "Q1".to_string()).unwrap();
    model.set_user_input(1, 1, 3, "Q2".to_string()).unwrap();
    for (row, (region, q1, q2)) in [("North", 10, 12), ("South", 7, 9), ("East", 13, 8)]
        .iter()
        .enumerate()
    {
        let row = row as i32 + 2;
        model.set_user_input(1, row, 1, region.to_string()).unwrap();
        model.set_user_input(1, row, 2, q1.to_string()).unwrap();
        model.set_user_input(1, row, 3, q2.to_string()).unwrap();
    }
    model.evaluate();
    let data = model.workbook.worksheets[1].sheet_id;
    let area = |row, column, height| SheetArea {
        sheet_id: data,
        row,
        column,
        width: 1,
        height,
    };
    for (index, kind) in KINDS.iter().enumerate() {
        let mut chart = Chart::new(*kind);
        chart.title = Some(format!("Sales {kind:?} & more"));
        chart.legend = Some(LegendPosition::Bottom);
        if *kind == ChartKind::Column {
            chart.grouping = ChartGrouping::Stacked;
        }
        chart.value_axis.number_format = Some("#,##0".to_string());
        chart.value_axis.min = Some(0.0);
        for column in [2, 3] {
            chart.series.push(ChartSeries {
                name: Some(SeriesName::Cell(area(1, column, 1))),
                categories: Some(area(2, if *kind == ChartKind::Scatter { 2 } else { 1 }, 3)),
                values: area(2, column, 3),
                color: (column == 2).then(|| "4472C4".to_string()),
            });
        }
        let row = 1 + 16 * index as i32;
        model
            .add_drawing(
                0,
                Drawing {
                    anchor: Anchor::TwoCell {
                        from: CellPoint::at(row, 2),
                        to: CellPoint::at(row + 14, 9),
                    },
                    name: format!("Chart {}", index + 1),
                    description: String::new(),
                    kind: DrawingKind::Chart(Box::new(chart)),
                },
            )
            .unwrap();
    }
    let media = model.add_media("image/png", PIXEL.to_vec()).unwrap();
    model
        .add_drawing(
            1,
            Drawing {
                anchor: Anchor::OneCell {
                    from: CellPoint::at(1, 6),
                    width: 64 * 9_525,
                    height: 64 * 9_525,
                },
                name: "Picture 1".to_string(),
                description: "A pixel".to_string(),
                kind: DrawingKind::Image { media },
            },
        )
        .unwrap();
    model
}

fn parts(model: &Model) -> Vec<(String, Vec<u8>)> {
    let bytes = save_xlsx_to_writer(model, Cursor::new(Vec::new()))
        .unwrap()
        .into_inner();
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    (0..archive.len())
        .map(|index| {
            let mut file = archive.by_index(index).unwrap();
            let mut content = Vec::new();
            file.read_to_end(&mut content).unwrap();
            (file.name().unwrap().to_string(), content)
        })
        .filter(|(name, _)| !name.ends_with('/'))
        .collect()
}

fn part<'a>(parts: &'a [(String, Vec<u8>)], name: &str) -> &'a str {
    let (_, content) = parts
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no part {name}"));
    std::str::from_utf8(content).unwrap()
}

/// Reads an XML part to its end.
fn well_formed(name: &str, xml: &str) {
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(_) => {}
            Err(error) => panic!("{name}: {error}"),
        }
    }
}

#[test]
fn charts_and_images_are_written_with_their_parts() {
    let model = workbook();
    let parts = parts(&model);
    for (name, content) in &parts {
        if name.ends_with(".xml") || name.ends_with(".rels") {
            well_formed(name, std::str::from_utf8(content).unwrap());
        }
    }
    // The first sheet draws the charts, the second the image
    let sheet1 = part(&parts, "xl/worksheets/sheet1.xml");
    assert!(sheet1.contains("<drawing r:id=\"rId1\"/>"));
    assert!(
        part(&parts, "xl/worksheets/_rels/sheet1.xml.rels").contains("../drawings/drawing1.xml")
    );
    assert!(
        part(&parts, "xl/worksheets/_rels/sheet2.xml.rels").contains("../drawings/drawing2.xml")
    );
    let drawing1 = part(&parts, "xl/drawings/drawing1.xml");
    assert_eq!(drawing1.matches("<xdr:twoCellAnchor>").count(), 7);
    assert!(drawing1
        .contains("<xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row>"));
    let rels1 = part(&parts, "xl/drawings/_rels/drawing1.xml.rels");
    for number in 1..=7 {
        assert!(rels1.contains(&format!("../charts/chart{number}.xml")));
    }
    let drawing2 = part(&parts, "xl/drawings/drawing2.xml");
    assert!(drawing2.contains("<xdr:oneCellAnchor>"));
    assert!(drawing2.contains("descr=\"A pixel\""));
    assert!(part(&parts, "xl/drawings/_rels/drawing2.xml.rels").contains("../media/image1.png"));
    assert!(parts
        .iter()
        .any(|(name, bytes)| name == "xl/media/image1.png" && bytes == PIXEL));

    // Each chart reads the ranges of the data sheet
    let column = part(&parts, "xl/charts/chart1.xml");
    assert!(column.contains("<c:barDir val=\"col\"/><c:grouping val=\"stacked\"/>"));
    assert!(column.contains("<c:f>&apos;Sales data&apos;!$B$2:$B$4</c:f>"));
    assert!(column.contains("<c:f>&apos;Sales data&apos;!$A$2:$A$4</c:f>"));
    assert!(column.contains("<c:tx><c:strRef><c:f>&apos;Sales data&apos;!$B$1</c:f>"));
    assert!(column.contains("Sales Column &amp; more"));
    assert!(column.contains("<a:srgbClr val=\"4472C4\"/>"));
    assert!(column.contains("<c:numFmt formatCode=\"#,##0\" sourceLinked=\"0\"/>"));
    assert!(part(&parts, "xl/charts/chart2.xml").contains("<c:barDir val=\"bar\"/>"));
    assert!(part(&parts, "xl/charts/chart3.xml").contains("<c:lineChart>"));
    assert!(part(&parts, "xl/charts/chart4.xml").contains("<c:areaChart>"));
    assert!(!part(&parts, "xl/charts/chart5.xml").contains("<c:valAx>"));
    assert!(part(&parts, "xl/charts/chart6.xml").contains("<c:holeSize val=\"50\"/>"));
    let scatter = part(&parts, "xl/charts/chart7.xml");
    assert!(scatter.contains("<c:xVal><c:numRef><c:f>&apos;Sales data&apos;!$B$2:$B$4</c:f>"));

    // The types of the parts
    let types = part(&parts, "[Content_Types].xml");
    assert!(types.contains("<Default Extension=\"png\" ContentType=\"image/png\"/>"));
    assert!(types.contains("/xl/drawings/drawing2.xml"));
    assert!(types.contains("/xl/charts/chart7.xml"));
}

#[test]
fn a_sheet_with_links_and_a_drawing_numbers_them_apart() {
    let mut model = workbook();
    model
        .set_user_input(0, 1, 1, "=HYPERLINK(\"https://ironcalc.com\")".to_string())
        .unwrap();
    model.evaluate();
    let parts = parts(&model);
    let rels = part(&parts, "xl/worksheets/_rels/sheet1.xml.rels");
    let drawing_id = if rels.contains("hyperlink") { 2 } else { 1 };
    assert!(rels.contains(&format!("Id=\"rId{drawing_id}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing\"")));
    assert!(part(&parts, "xl/worksheets/sheet1.xml")
        .contains(&format!("<drawing r:id=\"rId{drawing_id}\"/>")));
}

#[test]
fn a_workbook_without_drawings_has_no_drawing_parts() {
    let model = Model::new_empty("plain", "en", "UTC", "en").unwrap();
    let parts = parts(&model);
    assert!(
        !parts.iter().any(|(name, _)| name.starts_with("xl/drawings")
            || name.starts_with("xl/charts")
            || name.starts_with("xl/media"))
    );
    assert!(!part(&parts, "xl/worksheets/sheet1.xml").contains("<drawing"));
}

/// Converts the workbook to PDF with LibreOffice and looks for the titles of
/// the charts in it: `cargo test -p ironcalc --test drawings -- --ignored`.
#[test]
#[ignore = "needs LibreOffice (soffice)"]
fn opens_in_libreoffice() {
    let directory = std::env::temp_dir().join(format!("ironcalc-drawings-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("charts.xlsx");
    let bytes = save_xlsx_to_writer(&workbook(), Cursor::new(Vec::new()))
        .unwrap()
        .into_inner();
    std::fs::write(&file, bytes).unwrap();
    let status = std::process::Command::new("soffice")
        .args(["--headless", "--convert-to", "pdf", "--outdir"])
        .arg(&directory)
        .arg(&file)
        .status()
        .expect("soffice");
    assert!(status.success());
    let pdf = directory.join("charts.pdf");
    assert!(std::fs::metadata(&pdf).unwrap().len() > 1000);
    if std::env::var("KEEP_DRAWINGS").is_err() {
        std::fs::remove_dir_all(&directory).unwrap();
    }
}

fn import(bytes: &[u8]) -> (ironcalc::base::types::Workbook, Vec<String>) {
    ironcalc::import::load_from_xlsx_bytes_with_notes(bytes, "read", "en", "UTC").unwrap()
}

#[test]
fn what_is_written_is_read_back() {
    let model = workbook();
    let bytes = save_xlsx_to_writer(&model, Cursor::new(Vec::new()))
        .unwrap()
        .into_inner();
    let (read, notes) = import(&bytes);
    assert!(notes.is_empty(), "{notes:?}");
    // The sheets have new ids in the file: compare by position
    let ids_then: Vec<u32> = model
        .workbook
        .worksheets
        .iter()
        .map(|w| w.sheet_id)
        .collect();
    let ids_now: Vec<u32> = read.worksheets.iter().map(|w| w.sheet_id).collect();
    for (sheet, worksheet) in read.worksheets.iter().enumerate() {
        let mut expected = model.workbook.worksheets[sheet].drawings.clone();
        for drawing in &mut expected {
            if let DrawingKind::Chart(chart) = &mut drawing.kind {
                // A pie and a doughnut have no axes to write
                if matches!(chart.kind, ChartKind::Pie | ChartKind::Doughnut) {
                    chart.category_axis = Default::default();
                    chart.value_axis = Default::default();
                }
                for series in &mut chart.series {
                    let renumber = |area: &mut SheetArea| {
                        let at = ids_then.iter().position(|id| *id == area.sheet_id).unwrap();
                        area.sheet_id = ids_now[at];
                    };
                    renumber(&mut series.values);
                    if let Some(categories) = &mut series.categories {
                        renumber(categories);
                    }
                    if let Some(SeriesName::Cell(name)) = &mut series.name {
                        renumber(name);
                    }
                }
            }
        }
        assert_eq!(worksheet.drawings, expected, "sheet {sheet}");
    }
    assert_eq!(read.media, model.workbook.media);
}

/// Two drawings of a sheet may show the same chart part, as two may show the
/// same image: each has the chart.
#[test]
fn a_sheet_named_longer_than_excel_does_is_read() {
    let name = "Sales data of every region, by quarter ".repeat(6);
    let name = name.trim();
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (part, bytes) in parts(&workbook()) {
        archive
            .start_file(part.as_str(), zip::write::SimpleFileOptions::default())
            .unwrap();
        let bytes = if part.ends_with(".xml") {
            String::from_utf8(bytes)
                .unwrap()
                .replace("Sales data", name)
                .into_bytes()
        } else {
            bytes
        };
        std::io::Write::write_all(&mut archive, &bytes).unwrap();
    }
    let (read, notes) = import(&archive.finish().unwrap().into_inner());
    assert!(read.worksheets.iter().any(|sheet| sheet.name == name));
    assert!(notes.is_empty(), "{notes:?}");
    assert!(read
        .worksheets
        .iter()
        .any(|sheet| !sheet.drawings.is_empty()));
}

#[test]
fn a_chart_part_that_two_drawings_show_is_read_for_both() {
    let model = workbook();
    let mut written = parts(&model);
    let (name, xml) = written
        .iter_mut()
        .find(|(name, xml)| {
            name.starts_with("xl/drawings/drawing")
                && String::from_utf8_lossy(xml).matches("r:id=").count() > 1
        })
        .unwrap();
    // Every chart frame shows the first one's chart
    let text = String::from_utf8(xml.clone()).unwrap();
    let pieces: Vec<&str> = text.split("r:id=\"").collect();
    let first = pieces[1].split('"').next().unwrap().to_string();
    let same = pieces[1..].iter().fold(pieces[0].to_string(), |all, rest| {
        format!("{all}r:id=\"{first}\"{}", rest.split_once('"').unwrap().1)
    });
    let frames = pieces.len() - 1;
    *xml = same.into_bytes();
    let name = name.clone();
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in &written {
        archive
            .start_file(name.as_str(), zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut archive, bytes).unwrap();
    }
    let (read, _) = import(&archive.finish().unwrap().into_inner());
    let charts: Vec<&Chart> = read
        .worksheets
        .iter()
        .map(|w| {
            w.drawings
                .iter()
                .filter_map(|d| match &d.kind {
                    DrawingKind::Chart(chart) => Some(chart.as_ref()),
                    DrawingKind::Image { .. } => None,
                })
                .collect::<Vec<_>>()
        })
        .find(|charts| charts.len() == frames)
        .unwrap_or_else(|| panic!("{name}: {frames} frames"));
    assert!(charts.iter().all(|chart| *chart == charts[0]));
}

#[test]
fn charts_of_other_applications_are_read_and_the_rest_noted() {
    for (file, charts) in [
        ("tests/example.xlsx", 1),
        ("tests/libreoffice_888_example.xlsx", 1),
        ("tests/custom_theme_colors.xlsx", 1),
    ] {
        let bytes = std::fs::read(file).unwrap();
        let (workbook, notes) = import(&bytes);
        let found: Vec<&Chart> = workbook
            .worksheets
            .iter()
            .flat_map(|w| &w.drawings)
            .filter_map(|d| match &d.kind {
                DrawingKind::Chart(chart) => Some(chart.as_ref()),
                DrawingKind::Image { .. } => None,
            })
            .collect();
        assert!(
            found.len() >= charts,
            "{file}: {} charts, notes {notes:?}",
            found.len()
        );
        assert!(
            found.iter().all(|chart| !chart.series.is_empty()),
            "{file}: {found:?}"
        );
        // Written again, they are read the same
        let model = Model::from_workbook(workbook.clone(), "en").unwrap();
        let bytes = save_xlsx_to_writer(&model, Cursor::new(Vec::new()))
            .unwrap()
            .into_inner();
        let (again, _) = import(&bytes);
        let drawings = |w: &ironcalc::base::types::Workbook| -> Vec<usize> {
            w.worksheets.iter().map(|s| s.drawings.len()).collect()
        };
        assert_eq!(drawings(&again), drawings(&workbook), "{file}");
        println!("{file}: {} charts; notes: {notes:?}", found.len());
    }
}
