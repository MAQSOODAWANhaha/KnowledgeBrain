import json
from io import BytesIO
from zipfile import ZipFile

from docx import Document
import pytest

from docreader.integrations.artifacts import ArtifactStore
from docreader.llm.budget import RequestBudget
from docreader.tender.authoring_pipeline import generate_document
from docreader.tender.item_placement import REQUIREMENT_CHAIN_CONTRACT
from test_default_requirement_chain import _frozen_document
from test_phase1_bid_format import _snapshot


BAN = '本次招标不接受联合体投标。'
LETTER_ITEM = '（3）联合体协议书（如接受联合体投标）。'
JOINT_TEXT = '各成员共同确认本协议约定的分工。'
PRICE_TEXT = '投标人应在此处填写报价。'


async def _render(tmp_path, announcement, *, select_joint=True, amendment=None, price_heading='三、报价表'):
    text = '\n'.join([
        '第一章 招标公告', announcement, '第二章 投标人须知',
        '3.1.1 投标文件包括投标函、联合体协议书和报价表。',
        '3.1.2 投标人须知前附表规定不接受联合体投标的，投标文件不包括本章第 3.1.1(3) 目所指的联合体协议书。',
        '第六章 投标文件格式', '目录', '一、投标函', '二、联合体协议书（如有）', '三、报价表',
        '一、投标函', '我方递交的文件包括：', LETTER_ITEM,
        '二、联合体协议书', JOINT_TEXT, price_heading, PRICE_TEXT,
    ])
    store = ArtifactStore(tmp_path)
    main, _ = _frozen_document(store, 'main', 'main', text)
    records = [main]
    if amendment:
        extra, _ = _frozen_document(store, 'qualification-change', 'amendment', amendment)
        records.append(extra)
    snapshot = {**_snapshot(), 'frozen_ref': store.put_json({'documents': records})}

    async def execute(task, request, validate):
        if task == 'authoring_structure':
            return validate({'findings': []})
        assert task == 'directory_plan'
        lines = json.loads(request['messages'][1]['content'][0]['text'])['lines']
        # The last occurrence belongs to the signed form; the first may be in the format catalog.
        refs = {line.strip(): ref for ref, line in lines}
        headings = [('一、投标函', '投标函'), (price_heading, '报价表')]
        if select_joint and '二、联合体协议书' in refs:
            headings.insert(1, ('二、联合体协议书', '联合体协议书'))
        return validate({'chapters': [{'heading_refs': [refs[heading]], 'name': name} for heading, name in headings]})

    budget = RequestBudget(model='unused')
    ref = await generate_document(store, snapshot, budget, execute, outline_only=True,
                                  directory_contract='bid_format_source_outline_v1', requirement_chain_contract=REQUIREMENT_CHAIN_CONTRACT)
    outline = store.read_json(ref)
    exported = store.read_json(await generate_document(store, snapshot, budget, execute, outline=outline))
    word = Document(BytesIO(store.read_bytes(exported['docx_ref'])))
    with ZipFile(BytesIO(store.read_bytes(exported['package_ref']))) as package:
        gaps = json.loads(package.read('待补事项.json'))
    return [chapter['title'] for chapter in outline['chapters']], '\n'.join(p.text for p in word.paragraphs), gaps


@pytest.mark.parametrize('select_joint', [True, False], ids=['selected', 'omitted'])
async def test_project_ban_excludes_the_joint_form_and_preserves_fixed_letter_text(tmp_path, select_joint):
    titles, text, gaps = await _render(tmp_path, BAN, select_joint=select_joint)

    assert LETTER_ITEM in text and PRICE_TEXT in text
    assert JOINT_TEXT not in text
    assert not any('联合体协议书' in title for title in titles)
    assert any(g['code'] == 'outline_directory_excluded' and '联合体协议书' in g['detail']
               and '不接受联合体投标' in g['detail'] and '第1页' in g['detail'] for g in gaps)


async def test_independently_selected_unnumbered_form_after_joint_form_is_preserved(tmp_path):
    titles, text, _ = await _render(tmp_path, BAN, price_heading='报价表')
    assert '报价表' in titles and PRICE_TEXT in text
    assert JOINT_TEXT not in text and LETTER_ITEM in text


@pytest.mark.parametrize(('announcement', 'amendment'), [
    ('联合体投标的具体要求见须知。', None),
    (BAN, '补遗一\n投标资格变更：本项目接受联合体投标。'),
    ('第一标包不接受联合体投标。第二标包接受联合体投标。', None),
], ids=['conditional-instructions-only', 'superseding-addendum', 'different-lots'])
async def test_keep_joint_form_when_project_exclusion_cannot_be_established(tmp_path, announcement, amendment):
    titles, text, _ = await _render(tmp_path, announcement, amendment=amendment)

    assert any('联合体协议书' in title for title in titles)
    assert JOINT_TEXT in text and LETTER_ITEM in text and PRICE_TEXT in text
