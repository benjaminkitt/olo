use super::*;
use calamine::{Data, Reader};

#[test]
fn exchange_opens_in_another_reader_and_retains_formula_text_styles_and_names() {
    let mut book = Workbook::default();
    let first = book.sheet_mut();
    first.name = "April; Lee's".into();
    first.edit(Cell::default(), "Price & tax").unwrap();
    first.edit(Cell { row: 1, col: 0 }, "2.5").unwrap();
    first.edit(Cell { row: 1, col: 1 }, "'=A1").unwrap();
    let face = Style { bold: true, fill: Some([28, 121, 192]), ..Default::default() };
    first.set_style(Selection::single(Cell::default()), face.clone()).unwrap();
    first.layout.widths.insert(0, 168);
    book.name_range("PRICE", Selection::single(Cell { row: 1, col: 0 })).unwrap();
    book.add(Sheet::default(), "Summary").unwrap();
    let formula = "=SUM('April; Lee''s'!A2:A4,2)";
    book.sheet_mut().edit(Cell::default(), formula).unwrap();
    let alternate = Cell { row: 0, col: 1 };
    let typed = r#"=IF('April; Lee''s'!A2>0;"A; ""B; C""";"None")"#;
    let canonical = r#"=IF('April; Lee''s'!A2>0,"A; ""B; C""","None")"#;
    book.sheet_mut().edit(alternate, typed).unwrap();
    for ods in [false, true] {
        let (bytes, _) = export(&book, ods, &mut |_| Ok(())).unwrap();
        let mut other = calamine::open_workbook_auto_from_rs(Cursor::new(bytes.clone())).unwrap();
        let cells = other.worksheet_range("April; Lee's").unwrap();
        assert_eq!(cells.get_value((1, 0)), Some(&Data::Float(2.5)));
        assert_eq!(cells.get_value((1, 1)), Some(&Data::String("=A1".into())));
        let formulas = other.worksheet_formula("Summary").unwrap();
        let stored = formulas.get_value((0, 1)).unwrap();
        if ods {
            assert_eq!(stored, r#"of:=IF(['April; Lee''s'.A2]>0;"A; ""B; C""";"None")"#);
        } else {
            assert_eq!(stored, &canonical[1..]);
        }
        let (mut back, _) = import(&bytes, ods, &mut |_| Ok(())).unwrap();
        assert_eq!(back.sheets[0].text(Cell::default()), "Price & tax");
        assert_eq!(back.sheets[0].style(Cell::default()), face);
        assert_eq!(back.sheets[0].layout.widths[&0], 168);
        assert_eq!(back.sheets[0].text(Cell { row: 1, col: 1 }), "'=A1");
        assert_eq!(back.sheets[1].text(Cell::default()), formula);
        assert_eq!(back.sheets[1].text(alternate), canonical);
        back.active = 1;
        let calculated = formula::calculate_book(&back, &std::sync::atomic::AtomicBool::new(false), |_| {});
        assert_eq!(calculated[&alternate].as_ref().unwrap().display(), r#"A; "B; C""#);
        assert_eq!(back.names, book.names);
    }
}

#[test]
fn multiline_csv_fields_survive_office_round_trips_without_replacement_characters() {
    let mut tick = |_| Ok(());
    let sheet = Sheet::from_csv("Memo\r\n\"Order 1\r\nwrap in blue\tpaper\rnext day\"\r\n", &mut tick).unwrap();
    let book = Workbook::single(sheet);
    let at = Cell { row: 1, col: 0 };
    assert_eq!(book.sheet().text(at), "Order 1\r\nwrap in blue\tpaper\rnext day");
    for ods in [false, true] {
        let (bytes, _) = export(&book, ods, &mut tick).unwrap();
        let (back, _) = import(&bytes, ods, &mut tick).unwrap();
        assert_eq!(back.sheet().text(at), book.sheet().text(at));
    }
}

#[test]
fn an_oversized_repeated_row_is_rejected_before_expansion() {
    let mut out = Output { zip: ZipWriter::new(Cursor::new(Vec::new())), remaining: MAX_XML };
    out.put(
        "content.xml",
        r#"<spreadsheet><table name="Sheet1"><table-row number-rows-repeated="65536"><table-cell number-columns-repeated="1024" value-type="float" value="2"/></table-row></table></spreadsheet>"#,
    )
    .unwrap();
    let bytes = out.zip.finish().unwrap().into_inner();
    assert!(import(&bytes, true, &mut |_| Ok(())).is_err());
}
