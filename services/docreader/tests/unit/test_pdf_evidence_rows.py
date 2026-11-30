"""Cross-page tables must retain the physical identity of every source row."""
from io import BytesIO
import json

from pypdf import PdfWriter
from pypdf.generic import DecodedStreamObject, DictionaryObject, NameObject

from docreader.parser.pdf_parser import PDFParser


PARAMETERS = (("Parameter", "Limit", "Unit"), ("Noise", "55", "dB"), ("Température", "20", "C"))


def parse_tables(first, second):
    writer = PdfWriter()
    font = writer._add_object(DictionaryObject({
        NameObject("/Type"): NameObject("/Font"), NameObject("/Subtype"): NameObject("/Type1"),
        NameObject("/BaseFont"): NameObject("/Helvetica"), NameObject("/Encoding"): NameObject("/WinAnsiEncoding"),
    }))
    for top, rows in ((110, first), (282, second)):
        page = writer.add_blank_page(width=400, height=300)
        page[NameObject("/Resources")] = DictionaryObject({NameObject("/Font"): DictionaryObject({NameObject("/F1"): font})})
        xs = (24, 150, 260, 373)
        ys = [top - 30 * index for index in range(len(rows) + 1)]
        commands = [f"{x} {ys[-1]} m {x} {top} l S" for x in xs]
        commands.extend(f"{xs[0]} {y} m {xs[-1]} {y} l S" for y in ys)
        for row, values in enumerate(rows):
            for column, value in enumerate(values):
                commands.append(f"BT /F1 10 Tf {xs[column]+6} {ys[row]-19} Td <{value.encode('cp1252').hex()}> Tj ET")
        stream = DecodedStreamObject()
        stream.set_data("\n".join(commands).encode("ascii"))
        page[NameObject("/Contents")] = writer._add_object(stream)
    source = BytesIO()
    writer.write(source)
    return PDFParser(file_name="two-tables.pdf").parse(source.getvalue())


def test_same_geometry_with_unrelated_headers_keeps_separate_tables():
    document = parse_tables(PARAMETERS, (("Certificate", "Holder", "Expiry"), ("ISO9001", "ACME", "2028"),
                                          ("Permit", "ACME", "2030")))
    assert [unit.key for unit in document.structured_source_units if unit.grid] == [
        "page:0:table:0", "page:1:table:0"]
    assert document.metadata["table_continuations"] == []


def test_same_first_data_row_does_not_extend_the_repeated_header():
    document = parse_tables(PARAMETERS, (*PARAMETERS[:2], ("Température", "25", "C")))
    assert document.metadata["table_continuations"] == [{
        "kind": "ruled_table", "before_page": 0, "after_page": 1,
        "before_table_id": "page:0:table:0", "after_table_id": "page:1:table:0", "repeated_header_rows": 1,
    }]


def test_repeated_parameter_value_at_top_of_both_pages_is_not_a_header():
    values = (("Noise", "55", "dB"), ("Pressure", "100", "Pa"), ("Pressure", "110", "Pa"))
    document = parse_tables(values, (values[0], ("Pressure", "120", "Pa"), ("Pressure", "130", "Pa")))
    assert document.metadata["table_continuations"] == []


def test_duplicate_pdf_rows_have_distinct_utf8_ranges_within_their_physical_tables():
    first = (("Paramètre", "Limit", "Unit"), PARAMETERS[1], PARAMETERS[1])
    second = (*first[:2], ("Température", "25", "C"))
    document = parse_tables(first, second)
    source = document.content.encode("utf-8")
    contract = json.loads(document.metadata["source_contract"])
    tables = [unit for unit in contract["units"] if unit["kind"] == "table_region"]
    assert [(t["physical_locator"]["page_ordinal"], t["physical_locator"]["table_ordinal"]) for t in tables] == [
        (0, 0), (1, 0)]
    for table, expected in zip(tables, (first, second), strict=True):
        spans = table["rendered_spans"]
        actual = [source[s["start_byte"]:s["end_byte"]].decode("utf-8") for s in spans]
        assert actual == ["| " + " | ".join(row) + " |" for row in expected]
        assert all(a["end_byte"] < b["start_byte"] for a, b in zip(spans, spans[1:]))
    assert tables[0]["rendered_spans"][-1]["end_byte"] < tables[1]["rendered_spans"][0]["start_byte"]
