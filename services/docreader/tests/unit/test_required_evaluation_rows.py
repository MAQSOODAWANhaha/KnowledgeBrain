"""A direction to answer the evaluation chapter applies to its named native form."""

from io import BytesIO
import json
from zipfile import ZipFile

from docx import Document

from docreader.integrations.artifacts import ArtifactStore
from docreader.llm.budget import RequestBudget
from docreader.tender.authoring_export import export_authoring_document
from docreader.tender.authoring_pipeline import generate_document
from docreader.tender.bid_format_outline import BID_FORMAT_OUTLINE_CONTRACT
from docreader.tender.item_placement import REQUIREMENT_CHAIN_CONTRACT
from test_native_response_table import form_grid
from test_phase1_bid_format import _snapshot
from test_word_continuation_export import _store


MANDATE = ('注：投标人应对第三章评标办法中的各项评审条款进行逐条响应，单独列出各条款要求原文，'
           '并对响应情况加以详细描述，涉及需要提供证明材料的应列出所在文件及页码。')
HEADERS = ('序号', '评审因素', '评审标准', '评审依据')
CRITERIA = [
    ('资质证明', '所提供的证书须在有效期内。', '提供证书副本。'),
    ('既往业绩', '每个有效案例得1分，最高得2分。', '提供合同签署页。'),
]


def _grid(rows):
    return {'row_count': len(rows), 'column_count': len(rows[0]), 'cells': [
        {'row': r, 'column': c, 'row_span': 1, 'col_span': 1, 'text': text}
        for r, row in enumerate(rows) for c, text in enumerate(row)]}


async def _export(tmp_path, *, note=MANDATE, source_title='第三章 评标办法（综合评估法）', evaluation_pages=None):
    artifacts = ArtifactStore(tmp_path)
    if evaluation_pages is None:
        evaluation = [HEADERS, *[(str(i), *cells) for i, cells in enumerate(CRITERIA, 1)]]
        evaluation_pages = [[source_title, _grid(evaluation)]]
    deviation = [('序号', '招标文件章节及条款号', '投标文件章节及条款号', '偏差说明'), ('1', '', '', '')]
    pages = [*evaluation_pages,
             ['第四章 合同条款', '中标人应在交货后组织现场验收。'],
             ['第六章 投标文件格式', '一、响应表格式', form_grid(), note],
             ['二、偏差表格式', _grid(deviation)]]
    units = []
    for page, blocks in enumerate(pages):
        for block in blocks:
            ordinal = len(units)
            unit = {'unit_id': f'unit-{ordinal}', 'ordinal': ordinal, 'kind': 'section',
                    'locator': {'locator_kind': 'page', 'page_ordinal': page}, 'text': ''}
            if isinstance(block, str):
                unit['text'] = block
            else:
                unit.update(kind='table_region', grid=block, locator={'locator_kind': 'page_table',
                            'page_ordinal': page, 'table_ordinal': 0, 'left': 40, 'right': 500,
                            'top': 600, 'bottom': 300})
            units.append(unit)
    index_ref = _store(artifacts, units)
    index = artifacts.read_json(index_ref)
    record = {**index['document'], 'role': 'main', 'source_index_ref': index_ref, 'raw_ref': index['raw_ref']}
    snapshot = {**_snapshot(), 'frozen_ref': artifacts.put_json({'documents': [record]})}

    async def choose(task, request, validate):
        assert task == 'directory_plan'
        payload = json.loads(request['messages'][1]['content'][0]['text'])
        lines = {text: ref for ref, text in payload['lines']}
        return validate({'chapters': [
            {'heading_refs': [lines['一、响应表格式']], 'name': '响应表格式'},
            {'heading_refs': [lines['二、偏差表格式']], 'name': '偏差表格式'},
        ]})

    outline_ref = await generate_document(artifacts, snapshot, RequestBudget(model='unused'), choose,
                                          outline_only=True, directory_contract=BID_FORMAT_OUTLINE_CONTRACT,
                                          requirement_chain_contract=REQUIREMENT_CHAIN_CONTRACT)
    outline = artifacts.read_json(outline_ref)
    result = export_authoring_document(artifacts, outline, [])
    with ZipFile(BytesIO(artifacts.read_bytes(result['package_ref']))) as package:
        word = Document(BytesIO(package.read('投标文件.docx')))
        gaps = json.loads(package.read('待补事项.json'))
    response, ordinary = word.tables
    assert [c.text for c in response.rows[0].cells] == ['序号', '评价条款', '投标响应情况', '证明资料所在文件\n及页码']
    assert [[c.text for c in row.cells] for row in ordinary.rows] == [list(r) for r in deviation]
    assert all(not row.cells[2].text and not row.cells[3].text for row in response.rows[1:])
    assert response.rows[-1].cells[0].text == '……'
    return [row.cells[1].text for row in response.rows[1:] if row.cells[1].text], gaps


async def test_required_evaluation_clauses_are_in_the_original_response_table(tmp_path):
    texts, _ = await _export(tmp_path)
    assert len(texts) == len(CRITERIA)
    for text, required in zip(texts, CRITERIA, strict=True):
        assert all(fragment in text for fragment in required)
        assert '交货后组织现场验收' not in text


async def test_evaluation_form_without_an_instruction_keeps_blank_rows(tmp_path):
    texts, _ = await _export(tmp_path, note='注：填写后由投标人签章。')
    assert not texts


async def test_required_evaluation_form_records_missing_source_chapter(tmp_path):
    texts, gaps = await _export(tmp_path, source_title='第二章 投标人须知')
    assert not texts
    assert any('逐条' in issue['detail'] and ('待核' in issue['detail'] or '核对' in issue['detail'])
               for issue in gaps)


async def test_continued_evaluation_cells_keep_their_row_or_point_to_the_uncertain_page(tmp_path):
    start = _grid([HEADERS, ('1', '驻点服', '驻点服务时限不超过', '附服务')])
    end = _grid([('', '务', '两小时。', '计划书。'), ('2', '培训', '培训人数不少于十人。', '附培训大纲。')])
    start['widths_mm'] = end['widths_mm'] = [15, 30, 70, 40]
    texts, gaps = await _export(tmp_path, evaluation_pages=[['第三章 评标办法', start], [end]])
    compact = [''.join(text.split()) for text in texts]
    continued = [text for text in compact if '两小时。' in text or '计划书。' in text]
    if continued:
        assert len(continued) == 1
        assert all(part in continued[0] for part in ('驻点服务', '驻点服务时限不超过两小时。', '附服务计划书。'))
        assert '培训人数' not in continued[0]
        assert any('培训人数不少于十人。' in text and '附培训大纲。' in text for text in compact)
    else:
        assert any('2页' in issue['detail'] and ('跨页' in issue['detail'] or '续' in issue['detail'])
                   for issue in gaps)


async def test_scoring_prose_outside_grid_is_listed_or_left_as_an_explicit_gap(tmp_path):
    evaluation = _grid([HEADERS, ('1', *CRITERIA[0])])
    price = '报价满分30分；每高于基准价百分之一扣0.5分。'
    texts, gaps = await _export(tmp_path, evaluation_pages=[['第三章 评标办法', evaluation, '2.9 报价评审', price]])
    if not any(price in ''.join(text.split()) for text in texts):
        assert any('报价评审' in issue['detail'] and ('核' in issue['detail'] or '尚未' in issue['detail'])
                   for issue in gaps)
