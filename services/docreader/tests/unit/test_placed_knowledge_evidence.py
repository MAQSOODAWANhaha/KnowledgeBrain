"""Two placed requirements should use independent, source-backed writers."""
from copy import deepcopy

import pytest

from docreader.llm.budget import RequestBudget
from docreader.tender.authoring_coverage import attach_w2_proposal_answers, build_ledger, plan_queries
from docreader.tender.authoring.pipeline import bind_writing_response, plan_writing_tasks
from docreader.tender.item_placement import place_items


ARTIFACT = {'sha256': 'a' * 64, 'relative_path': 'aa/' + 'a' * 64, 'size': 16,
            'media_type': 'application/json'}
TEMPLATE = {'source_ref': {'source_index_ref': ARTIFACT, 'unit_id': 'price-table'}, 'selectors': []}
PROOF_FILE = {'sha256': 'b' * 64, 'relative_path': 'bb/' + 'b' * 64, 'size': 16,
              'media_type': 'application/pdf'}
NOISE = '依据产品手册填报所投型号噪声限值、单位和工作条件，注明出处。'
PROOF = '列明服务证书编号和有效期，并附制造商服务资质的扫描原件。'
SIGN = '法定代表人须在原式签名栏亲笔签名。'
PRICE = '按原清单填写本次投标总报价并签章。'
UNSETTLED = '适用性有待核定的其他证明。'


def form(identity, purpose, *, template=False):
    return {'target_id': identity, 'kind': 'form', 'purpose': purpose, 'rule_refs': [], 'source_refs': [],
            'manual_fill': True, 'support_origins': ['tender'], 'template_refs': [TEMPLATE] if template else []}


def rule(identity, text, fields, documents=()):
    submission = {'fields': fields}
    if documents:
        submission['documents'] = list(documents)
    return {'rule_ref': {'item_ref': {'artifact_ref': ARTIFACT, 'item_id': identity}},
            'semantic': {'kind': 'submission_requirement', 'text': text, 'submission': submission},
            'evidence': [{'document_id': 'synthetic-tender', 'page': 0, 'quote': text}]}


def advertised_choices(payload):
    return {f"{p['id']}:{mode}" for p in payload['positions']
            for mode, allowed in payload.get('evidence_targets', {}).items()
            if allowed == 'all' or p['id'] in allowed}


async def prepare(chapter_forms, rows, destinations):
    chapters = [{'chapter_id': source['target_id'] + '-chapter', 'title': title,
                 'targets': [deepcopy(source)], 'children': []} for title, source in chapter_forms]
    base = {'chapters': chapters, 'issues': [], 'search_intents': []}

    async def ask(_execute, _budget, _task, payload, validate):
        # Replay the bidder's obligations, never return a location absent from this catalogue.
        advertised = advertised_choices(payload)
        decisions = []
        for requirement, choice in zip(payload['requirements'], destinations, strict=True):
            if choice and requirement['text'] in (NOISE, PROOF):
                role = 'attachment' if requirement['text'] == PROOF else 'answer'
                alias = f'{choice}:{role}'
                if alias in advertised:
                    choice = alias
            decisions.append([requirement['id'], choice])
        return validate({'placements': decisions})

    outlined, _ = await place_items(base, rows, RequestBudget(), None, ask, lambda _: True)
    attach_w2_proposal_answers(outlined)
    tasks = plan_writing_tasks(outlined)
    requirements = {'rules': [{'rule_ref': row['rule_ref'], 'rule': row['semantic']} for row in rows]}
    ledger = build_ledger(outlined, requirements)
    queries = plan_queries(outlined, tasks, ledger, requirements)['search']
    return outlined, tasks, ledger, queries


def assert_ownership(source, row, target, ledger):
    # Source text remains unchanged and manually filled. Only a separately bound target owns this obligation.
    assert source['manual_fill'] and source['support_origins'] == ['tender']
    assert target['target_id'] != source['target_id']
    assert not target['manual_fill'] and target['support_origins'] == ['knowledge']
    assert source['target_id'] in target['related_target_ids']
    assert [e['target_id'] for e in ledger if e['rule_ref'] == row['rule_ref']] == [target['target_id']]


@pytest.mark.asyncio
@pytest.mark.parametrize(('text', 'item', 'as_original'), [
    (NOISE, rule('noise', NOISE, ['型号', '噪声限值', '工况']), False),
    (PROOF, rule('certificate', PROOF, ['证号', '有效期'], ['服务资质扫描原件']), True),
], ids=['parameter', 'proof-original'])
async def test_placed_evidence_obligation_reaches_the_correct_writer(text, item, as_original):
    source = form('source', text)
    out, tasks, ledger, queries = await prepare([('技术或资质响应', source)], [item], ['t1'])
    assert [(q['query'], q['include_original']) for q in queries] == [(text, as_original)]
    query, = queries
    targets = {t['target_id']: t for t in out['chapters'][0]['targets']}
    target = targets[query['target_id']]
    assert targets['source']['purpose'] == text
    assert_ownership(targets['source'], item, target, ledger)
    assert target['kind'] == ('attachment' if as_original else 'narrative')
    task, = [task for task in tasks if target['target_id'] in [t['target_id'] for t in task['targets']]]
    target_alias = f"t{next(i for i, t in enumerate(task['targets'], 1) if t['target_id'] == target['target_id'])}"
    material = {'material_id': 'selected', 'title': '所选资料', 'text': '证号 A-17' if as_original else '噪声为 50 dB',
                'usage': 'reference', 'attachment': as_original, 'original_ref': PROOF_FILE if as_original else None,
                'locator': {'kind': 'search_excerpt', 'target_ids': [target['target_id']], 'evidence_usable': True}}
    raw = {'blocks': [{'kind': 'paragraph', 'text': material['text'], 'target_ids': [target_alias],
                       'support_ids': ['k1']}], 'attachment_ids': ['k1'] if as_original else []}
    bound = bind_writing_response(task, raw, {}, [material])
    assert bound['blocks'][0]['material_ids'] == ['selected']
    assert [a['artifact_ref'] for a in bound['attachments']] == ([PROOF_FILE] if as_original else [])
    if as_original:
        text_only = {**material, 'attachment': False, 'original_ref': None}
        assert bind_writing_response(task, raw, {}, [text_only])['attachments'] == []


@pytest.mark.asyncio
async def test_mixed_form_keeps_manual_obligations_out_of_enterprise_queries():
    source = form('joint', '联合技术及资格说明。末尾签名。')
    fixed = form('fixed', '报价原表（由经办人填写并签章）', template=True)
    rows = [rule('noise', NOISE, ['噪声限值']),
            rule('certificate', PROOF, ['证号'], ['服务资质扫描原件']),
            rule('signature', SIGN, ['签名']), rule('quote', PRICE, ['总价', '公章']),
            rule('pending', UNSETTLED, ['证号'], ['待核证明'])]
    result, _, ledger, queries = await prepare([('联合响应', source), ('开标一览表', fixed)], rows,
                                               ['t1', 't1', 't1', 't2', None])
    owners = {t['target_id']: t for c in result['chapters'] for t in c['targets']}
    actual = [(q['query'], q['include_original']) for q in queries]
    assert sorted(actual) == sorted([(NOISE, False), (PROOF, True)]), actual
    by_query = {q['query']: owners[q['target_id']] for q in queries}
    assert by_query[NOISE]['target_id'] != by_query[PROOF]['target_id']
    for row in rows[:2]:
        assert_ownership(owners['joint'], row, by_query[row['semantic']['text']], ledger)
    assert owners['joint']['purpose'] == source['purpose']
    assert owners['fixed']['template_refs'] == [TEMPLATE]
    for row, (position, status) in zip(rows[2:], [('joint', 'manual'), ('fixed', 'manual'), (None, 'pending')], strict=True):
        entry, = [e for e in ledger if e['rule_ref'] == row['rule_ref']]
        assert (entry['target_id'], entry['resolution'], entry['query_ids']) == (position, status, [])


@pytest.mark.asyncio
async def test_fixed_price_grid_never_offers_a_proof_writer_or_accepts_a_forged_one():
    from docreader.llm.request import ModelContractError

    template = form('price', '开标一览表，含价格与签章栏。', template=True)
    outline = {'issues': [], 'chapters': [{'chapter_id': 'price-chapter', 'title': '开标一览表',
                                          'targets': [template], 'children': []}]}
    line = rule('quote', PRICE, ['价格', '签章'])
    async def ask(_execute, _budget, _task, payload, validate):
        advertised = advertised_choices(payload)
        for forged in ('t1:answer', 't1:attachment'):
            assert forged not in advertised
            with pytest.raises(ModelContractError):
                validate({'placements': [['r1', forged]]})
        return validate({'placements': [['r1', 't1']]})

    result, _ = await place_items(outline, [line], RequestBudget(), None, ask, lambda _: True)
    requirements = {'rules': [{'rule_ref': line['rule_ref'], 'rule': line['semantic']}]}
    entry, = build_ledger(result, requirements)
    assert (entry['resolution'], entry['rule_ref']) == ('manual', line['rule_ref'])
    assert plan_queries(result, plan_writing_tasks(result), [entry], requirements)['search'] == []
    assert result['chapters'][0]['targets'][0]['template_refs'] == [TEMPLATE]


@pytest.mark.asyncio
async def test_attachment_for_inspection_retains_the_source_obligation():
    text = '附所选扫描样件供核对，注明样件无效。'
    item = rule('sample', text, ['样件标识'], ['所选扫描样件'])
    source = form('origin', text)
    outline, _, ledger, queries = await prepare([('资料核对', source)], [item], ['t1:attachment'])
    original, attachment = outline['chapters'][0]['targets']
    assert_ownership(original, item, attachment, ledger)
    assert attachment['kind'] == 'attachment' and attachment['rule_refs'] == [item['rule_ref']]
    assert '证明' not in attachment['purpose']
    assert [(q['query'], q['include_original']) for q in queries] == [(text, True)]


def test_existing_linked_answer_is_reused_and_manual_only_scopes_remain_closed():
    from docreader.tender.item_placement import bind_placements, placement_positions

    source = form('origin', NOISE)
    row = rule('param', NOISE, ['技术参数'])
    source['rule_refs'] = [row['rule_ref']]
    answer = {**form('existing', NOISE), 'kind': 'narrative', 'manual_fill': False,
              'support_origins': ['knowledge'], 'related_target_ids': ['origin']}
    base = {'issues': [{'code': 'outline_directory_applicability_unconfirmed', 'target_id': 'unread',
                        'detail': '适用范围待核。'}],
            'chapters': [{'chapter_id': 'c1', 'title': '参数', 'children': [],
                          'targets': [source, answer, form('unread', '待核格式说明')]},
                         {'chapter_id': 'n', 'title': '递交说明', 'presentation_role': 'submission_note',
                          'targets': [], 'children': [{'chapter_id': 'n1', 'title': '签收', 'children': [],
                                                      'targets': [form('delivery', SIGN)]}]}]}
    pos = placement_positions(base)
    assert pos['t1']['evidence_targets']['t1:answer'] == 'existing'
    assert all('evidence_targets' not in pos[key] for key in ('t2', 't3', 't4'))
    for _ in range(2):
        base = bind_placements(base, placement_positions(base), {'r1': row}, {'r1': 't1:answer'})
    first, second, _ = base['chapters'][0]['targets']
    assert first['rule_refs'] == []
    assert second['target_id'] == 'existing' and second['rule_refs'] == [row['rule_ref']]


def test_text_can_be_adopted_without_certifying_an_absent_original():
    from docreader.tender.authoring_coverage import settle_coverage, unit_fingerprint

    target = {**form('proof', PROOF), 'kind': 'attachment', 'manual_fill': False, 'support_origins': ['knowledge']}
    task = {'task_id': 'writing', 'chapter_id': 'qualification', 'targets': [target]}
    material = {'material_id': 'excerpt', 'title': '证书摘要', 'text': '证号 S-018', 'usage': 'reference',
                'attachment': False, 'original_ref': None, 'locator': {'kind': 'search_excerpt', 'evidence_usable': True}}
    raw = {'blocks': [{'kind': 'paragraph', 'text': material['text'], 'support_ids': ['k1'], 'target_ids': ['t1']}]}
    unit = bind_writing_response(task, raw, {}, [material])
    assert unit['blocks'][0]['material_ids'] == ['excerpt'] and unit['attachments'] == []
    assert any('原件' in detail for detail in unit['gaps'])
    entry = {'coverage_id': 'c1', 'target_id': 'proof', 'resolution': 'content'}
    assessment = {'coverage_id': 'c1', 'result': 'supported', 'scope_complete': True, 'review_round': 0,
                  'content_refs': [{'task_id': 'writing', 'content_ids': ['b1']}], 'required_task_ids': ['writing'],
                  'reviewed_task_ids': ['writing'], 'unit_fps': {'writing': unit_fingerprint(unit)}}
    settled, = settle_coverage([entry], [unit], [ARTIFACT], [assessment], required_originals={'proof'})
    assert settled['assessment'] == 'partial' and settled['material_ids'] == ['excerpt']
    assert 'coverage_attachment_missing' in settled['gap_codes']

    material.update(attachment=True, original_ref=PROOF_FILE)
    unit = bind_writing_response(task, {**raw, 'attachment_ids': ['k1']}, {}, [material])
    assert not unit['gaps'] and unit['attachments'][0]['artifact_ref'] == PROOF_FILE
    assessment['unit_fps'] = {'writing': unit_fingerprint(unit)}
    for ids, expected in [(['b1'], 'partial'), (['b1', 'a1'], 'supported')]:
        assessment['content_refs'][0]['content_ids'] = ids
        settled, = settle_coverage([entry], [unit], [ARTIFACT], [assessment], required_originals={'proof'})
        assert settled['assessment'] == expected
        assert 'coverage_attachment_missing' not in settled['gap_codes']


@pytest.mark.asyncio
async def test_saved_outline_writes_readable_fields_when_the_proof_file_is_missing(tmp_path):
    from docreader.integrations.artifacts import ArtifactStore
    from docreader.tender.authoring.pipeline import generate_document
    from docreader.tests.unit.test_authoring_grounding import budget, document_text, payload, snapshot

    store = ArtifactStore(tmp_path)
    fixed = snapshot()
    target = {**form('proof', '填写样件编号，另附原件。'), 'kind': 'attachment',
              'manual_fill': False, 'support_origins': ['knowledge']}
    outline = {'schema_version': 2, 'authoring_input': fixed, 'issues': [],
               'chapters': [{'chapter_id': 'cert', 'title': '样件核对', 'children': [], 'targets': [target]}]}
    excerpt = {'material_id': 'excerpt', 'title': '样件登记摘录', 'text': '样件编号 S-018。',
               'attachment': True, 'original_ref': PROOF_FILE,
               'locator': {'kind': 'search_excerpt', 'target_ids': ['proof'], 'evidence_usable': True,
                           'is_current': False, 'selected_for_execution': True}}
    observed = []

    async def execute(stage, request, validate):
        data = payload(request)
        if stage in ('authoring_basis', 'authoring_write', 'authoring_review'):
            view = data['units'][0] if stage == 'authoring_review' else data
            support, = [s for s in view['supports'] if s['origin'] == 'knowledge']
            assert support['attachment'] is False and support['locator']['is_current'] is False
            assert '已选' in support['locator']['version_scope']
            observed.append(stage)
            if stage == 'authoring_write':
                return validate({'blocks': [{'kind': 'paragraph', 'text': support['text'],
                                 'target_ids': ['t1'], 'support_ids': [support['support_id']]}]})
        return validate({} if stage == 'authoring_basis' else {'findings': []})

    result = store.read_json(await generate_document(store, fixed, budget(), execute, materials=[excerpt], outline=outline))
    assert observed == ['authoring_basis', 'authoring_write', 'authoring_review']
    unit, = [store.read_json(ref) for ref in result['unit_refs']]
    assert unit['blocks'][0]['material_ids'] == ['excerpt'] and unit['attachments'] == []
    assert excerpt['text'] in document_text(store, result)
    assert any('原件' in msg for msg in unit['gaps'])
    assert any('coverage_attachment_missing' in e['gap_codes'] for e in store.read_json(result['coverage_ref'])['entries'])
