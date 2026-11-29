import json
from io import BytesIO
from zipfile import ZipFile

from docx import Document
import pytest

from docreader.integrations.artifacts import ArtifactStore
from docreader.tender.authoring_pipeline import generate_document
from docreader.tender.evidence.references import EvidenceRepository
from docreader.tender.item_placement import REQUIREMENT_CHAIN_CONTRACT
from test_authoring_pipeline_boundaries import budget, payload, snapshot


RECEIPT = '问题澄清通知（编号：    ）已收悉，现澄清、说明或补正如下。'
PRICE_NOTE = '请逐项填写本次报价的构成。'
FORMAL_NOTE = '本投标人就首轮报价的计价条件作如下说明。'


async def _draft(tmp_path, *, outside_name, outside_body):
    pages = [
        f'第二章 投标人须知\n{outside_name}\n评标委员会：\n{outside_body}',
        f'第六章 投标文件格式\n一、投标函\n投标函正文。\n二、正式澄清说明\n{FORMAL_NOTE}',
    ]
    store = ArtifactStore(tmp_path)
    fixed = snapshot(store, [{'text': text} for text in pages])
    document, = store.read_json(fixed['frozen_ref'])['documents']
    index = EvidenceRepository(store).source_index(document['source_index_ref'])
    row = next(r for r in index.ranges if outside_body in r['text'])
    # Extraction can omit conditions even though the cited form states when it is usable.
    rule = {'item_id': 'clarification', 'kind': 'submission_requirement',
            'text': f'投标人按书面要求提交《{outside_name}》。', 'submission': {'documents': [outside_name]},
            'evidence': [{'range_id': row['range_id'], 'quote': outside_body}]}
    fixed['extract_refs'] = [store.put_json({'items': [rule]})]

    async def execute(task, request, validate):
        data = payload(request)
        if task == 'directory_plan':
            refs = {line.strip(): ref for ref, line in data['lines']}
            return validate({'chapters': [{'heading_refs': [refs['一、投标函']], 'name': '投标函'},
                                          {'heading_refs': [refs['二、正式澄清说明']], 'name': '正式澄清说明'}]})
        if task == 'item_placement':
            positions = [p['id'] for p in data['positions'] if p['title_path'][-1] == outside_name]
            return validate({'placements': [[r['id'], next(iter(positions), None)] for r in data['requirements']]})
        assert task == 'authoring_structure'
        return validate({'findings': []})

    outline = store.read_json(await generate_document(store, fixed, budget(), execute, outline_only=True,
        directory_contract='bid_format_source_outline_v1', requirement_chain_contract=REQUIREMENT_CHAIN_CONTRACT))
    result = store.read_json(await generate_document(store, fixed, budget(), execute, outline=outline))
    with ZipFile(BytesIO(store.read_bytes(result['package_ref']))) as package:
        word = Document(BytesIO(package.read('投标文件.docx')))
        text = '\n'.join(p.text for p in word.paragraphs)
        requirements = json.loads(package.read('招标要求底稿.json'))['rules']
        assert [r['rule']['item_id'] for r in requirements] == [rule['item_id']]
        gaps = json.loads(package.read('待补事项.json'))
        notes = package.read('提交要求与待办.md').decode()
    assert FORMAL_NOTE in text
    return [ch['title'] for ch in outline['chapters']], text, gaps, notes


async def test_received_notice_form_is_a_named_later_action_not_an_initial_chapter(tmp_path):
    name = '问题的澄清'
    titles, text, gaps, notes = await _draft(tmp_path, outside_name=name, outside_body=RECEIPT)

    assert name not in titles
    assert RECEIPT not in text
    assert any(name in g['detail'] and '通知' in g['detail'] and '评标' in g['detail'] for g in gaps)
    assert name in notes and '通知' in notes


@pytest.mark.parametrize('name', ['报价澄清说明', '问题的澄清'])
async def test_initially_required_clarification_and_formal_clarification_stay(tmp_path, name):
    titles, text, _, _ = await _draft(tmp_path, outside_name=name, outside_body='随初次投标文件提交。' + PRICE_NOTE)

    assert name in titles and PRICE_NOTE in text
    assert '正式澄清说明' in titles
