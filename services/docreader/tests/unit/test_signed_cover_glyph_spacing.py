from io import BytesIO

from docx import Document
from docx.shared import Pt
from pypdf import PdfWriter
from pypdf.generic import DecodedStreamObject, DictionaryObject, NameObject

from docreader.integrations.artifacts import ArtifactStore
from docreader.tender.evidence.references import EvidenceRepository, SourceIndex
from docreader.tender.signed_cover_layout import write_pdf_cover


def test_ink_spacing_and_real_word_gap_before_signature_rules(tmp_path):
    writer = PdfWriter()
    page = writer.add_blank_page(width=300, height=200)
    font = DictionaryObject({NameObject('/Type'): NameObject('/Font'), NameObject('/Subtype'): NameObject('/Type1'),
                             NameObject('/BaseFont'): NameObject('/Courier')})
    page[NameObject('/Resources')] = DictionaryObject({NameObject('/Font'): DictionaryObject({
        NameObject('/F1'): writer._add_object(font)})})
    stream = DecodedStreamObject()
    # 1.5 pt character spacing, one printed space between Signing and Agent.
    stream.set_data(b'BT /F1 12 Tf 1.5 Tc 40 120 Td (Signing Agent:) Tj ET '
                    b'BT /F1 12 Tf 0 Tc 210 120 Td (Sign) Tj ET 163 117 m 205 117 l S '
                    b'BT /F1 12 Tf 0 Tc 40 70 Td (Date:) Tj ET 80 67 m 155 67 l S')
    page[NameObject('/Contents')] = writer._add_object(stream)
    pdf = BytesIO()
    writer.write(pdf)

    store = ArtifactStore(tmp_path)
    record = {'document_id': 'main', 'document_version': '1',
              'original_ref': store.put_bytes(pdf.getvalue(), 'application/pdf')}
    frozen_text = 'S i g n i n g A g e n t : Sign\nDate:'
    location = {'locator_kind': 'page', 'page_ordinal': 0}
    unit = {'unit_id': 'label', 'ordinal': 0, 'kind': 'section', 'locator': location, 'text': frozen_text}
    raw = {'schema_version': 2, 'original_ref': record['original_ref'], 'images': {}, 'ocr': {}, 'units': [unit],
           'source_contract': {'page_manifest': [], 'units': [{'unit_id': 'label', 'section_id': 'label',
                'heading_path': 'label', 'parent_section_id': None, 'physical_locator': location}]}}
    index = SourceIndex(record, raw)
    index_ref = store.put_json(index.descriptor(store.put_json(index.raw)))
    frozen = store.put_json({'documents': [{**record, 'source_index_ref': index_ref}]})

    word = Document()
    section = word.sections[0]
    section.page_width, section.page_height, section.left_margin = Pt(300), Pt(200), Pt(20)
    assert write_pdf_cover(word, store, EvidenceRepository(store), {'frozen_ref': frozen},
                           {'source_index_ref': index_ref, 'unit_id': 'label'}, frozen_text)
    sign, date = [p for p in word.paragraphs if p.text.strip()]
    margin = section.left_margin
    assert margin is not None
    for paragraph, right in ((sign, 205), (date, 155)):
        stops = [stop.position.pt + margin.pt for stop in paragraph.paragraph_format.tab_stops]
        tabs = [run for run in paragraph.runs if run.text == '\t']
        assert len(tabs) == len(stops)
        assert [x for x, run in zip(stops, tabs) if run.underline] == [right]
    assert sign.text.split('\t', 1)[0] == 'Signing Agent:'
    assert sign.text.endswith('Sign') and date.text.startswith('Date:')
