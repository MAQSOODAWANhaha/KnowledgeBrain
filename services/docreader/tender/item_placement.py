"""New requirement chain: fill missing submission forms and place verified items by short ID.

Rules and five questions: business-workflow「新链：格式补位与事项归属」; fields: field dictionary.
"""

import asyncio
from copy import deepcopy
import json
import re
from typing import Annotated

from pydantic import Field, ValidationError

from docreader.llm.request import ModelBudgetError, ModelContractError, ModelWorkUnitExhausted
from docreader.tender.authoring_coverage import PENDING_OUTLINE_ISSUE_CODES, knowledge_answer, rule_ref_key
from docreader.tender.bid_format_outline import _NOT_APPLICABLE, _page_edges
from docreader.tender.directory.compiler import _FORMAT_ITEM, _REVISIONS, _ROLE_LABEL
from docreader.tender.schema import Contract, Text
from docreader.tender.status import AuthoringTask

REQUIREMENT_CHAIN_CONTRACT = 'single_requirement_chain_v1'
PLACEMENT_OPERATION = 'place_items_v1'
EVALUATION_PENDING_DETAIL = '模型建议按评标程序处理，请按原件核定是否另设响应。'
NOT_REQUIRED = {
    'evaluation': '评标程序或评委动作，投标文件不需单独响应。',
    'performance': '签约后才发生的合同手续，投标文件不需说明。',
    'document_wide': '整份投标文件的格式、份数或递交约束。',
    'not_applicable': '原文明示本项目不适用。',
}
_SEMANTIC = ('kind', 'subject', 'scope', 'text', 'conditions', 'exceptions', 'submission', 'consequence', 'scoring')
_EVIDENCE_KINDS = {'answer': 'narrative', 'attachment': 'attachment'}
_OPENING = 120
# Keep each batch small enough to avoid long-tail reasoning bloat while fitting in one parallel wave.
PLACEMENT_BATCH_ITEMS = 120
# Stop a batch at half the input window. Packing to the ceiling still fits, but the relay
# spends many minutes before the first token.
PLACEMENT_BATCH_INPUT_FRACTION = 0.5


class ItemPlacementResponse(Contract):
    placements: list[Annotated[list[Text | None], Field(min_length=2, max_length=2)]]


def _compact(text):
    return re.sub(r'\s+', '', text or '')


def _chapters(chapters, titles=(), *, skip_covers=False, submission_note=False):
    for chapter in chapters:
        if skip_covers and chapter.get('presentation_role') == 'cover':
            continue
        path = (*titles, chapter['title'])
        note = submission_note or chapter.get('presentation_role') == 'submission_note'
        yield path, chapter, note
        yield from _chapters(chapter.get('children', []), path, skip_covers=skip_covers, submission_note=note)


def _walk(chapters, titles=(), *, skip_covers=False):
    for path, chapter, _ in _chapters(chapters, titles, skip_covers=skip_covers):
        for target in chapter.get('targets', []):
            yield path, target


def _items(context):
    """Verified ledger rows with semantic fields and frozen evidence pages."""
    pages = {}
    frozen = context.artifacts.read_json(context.input['frozen_ref'])
    for document in frozen['documents']:
        index = context.repository.source_index(document['source_index_ref'])
        for identity, record in index.by_id.items():
            locator = record.get('physical_locator') or record.get('locator') or {}
            pages[identity] = (document['document_id'], locator.get('page_ordinal'))
    rows = []
    for value in context.payload['rules']:
        body = value.get('item') or value['effective_rule']
        evidence = []
        for entry in body.get('evidence', []):
            document_id, page = pages.get(context.range_roots.get(entry['range_id'], entry['range_id']), (None, None))
            evidence.append({'document_id': document_id, 'page': page, 'quote': entry['quote']})
        rows.append({'rule_ref': context.rules[value['rule_id']],
                     'semantic': {key: deepcopy(body[key]) for key in _SEMANTIC if key in body},
                     'evidence': evidence})
    return rows


def _grid_points(documents):
    points = set()
    for document in documents:
        identity = document['document_id']
        parts = document.get('template_parts') or {}
        for page, units in enumerate(document.get('line_units') or []):
            for line, unit_id in enumerate(units or []):
                if unit_id in parts:
                    points.add((identity, page, line))
    return points


def _existing_plan_lines(plan):
    lines, ids = set(), set()
    for node in plan.get('nodes', []):
        if isinstance(node.get('id'), str):
            ids.add(node['id'])
        heading = node.get('heading')
        if isinstance(heading, dict) and all(k in heading for k in ('document_id', 'page', 'line')):
            lines.add((heading['document_id'], heading['page'], heading['line']))
        for window in node.get('body_windows') or ():
            doc_id, page = window['document_id'], window['page']
            for line_no in range(window['start_line'], window['end_line'] + 1):
                lines.add((doc_id, page, line_no))
    return lines, ids


def _partition_form_windows(document_id, pages, start_page, start_line, last_page, *,
                            next_point, existing_lines, format_pages, page_edges):
    """Copy lines from heading through last_page without crossing boundaries or page edges."""
    windows = []
    for current in range(start_page, last_page + 1):
        if (document_id, current) in format_pages:
            break
        start = start_line if current == start_page else 0
        count = len(pages[current].splitlines())
        stopped = False
        for line_no in range(start, count):
            if next_point is not None and (current, line_no) >= next_point:
                stopped = True
                break
            if (document_id, current, line_no) in existing_lines:
                stopped = True
                break
            if (document_id, current, line_no) in page_edges and (current, line_no) != (start_page, start_line):
                continue
            if windows and windows[-1]['page'] == current and windows[-1]['end_line'] + 1 == line_no:
                windows[-1]['end_line'] = line_no
            else:
                windows.append({'document_id': document_id, 'page': current,
                                'start_line': line_no, 'end_line': line_no})
        if stopped:
            break
    return windows


def submission_form_nodes(documents, plan, items, format_pages):
    """Plan nodes for named submission forms that the bid-format chapter does not contain.

    BUG-332: an amendment or clarification that restates a form already in the outline is added too, as a conflict.
    BUG-350: candidates are sorted per document and partitioned before the next candidate, existing nodes, or format_pages.
    """
    named = {}
    for node in plan.get('nodes', []):
        raw_name = node.get('name') or ''
        named[_compact(raw_name)] = node
        stripped = _FORMAT_ITEM.sub('', raw_name.strip(), count=1).strip()
        if stripped:
            named.setdefault(_compact(stripped), node)
    existing_lines, existing_ids = _existing_plan_lines(plan)
    page_edges = _page_edges(documents) - _grid_points(documents)
    roles = {document['document_id']: document.get('role') or 'main' for document in documents}
    wanted = {}
    for row in items:
        if row['semantic'].get('kind') != 'submission_requirement':
            continue
        for name in (row['semantic'].get('submission') or {}).get('documents') or []:
            key = _compact(name)
            outside = [e for e in row['evidence'] if e['page'] is not None
                       and (e['document_id'], e['page']) not in format_pages]
            if key in named:
                outside = [e for e in outside if roles.get(e['document_id']) in _REVISIONS]
            if key and outside:
                wanted.setdefault(key, {'name': name.strip(), 'rows': [], 'evidence': [], 'conflict': named.get(key)})
                wanted[key]['rows'].append(row)
                wanted[key]['evidence'].extend(outside)
    by_id = {document['document_id']: document for document in documents}
    candidates, claimed_headings = [], set()
    for key, entry in wanted.items():
        heading = None
        for document_id, page in sorted({(e['document_id'], e['page']) for e in entry['evidence']}):
            document = by_id.get(document_id)
            if document is None:
                continue
            for candidate in (page - 1, page):
                if 0 <= candidate < len(document['pages']) and (document_id, candidate) not in format_pages:
                    lines = document['pages'][candidate].splitlines()
                    found = next(
                        (i for i, text in enumerate(lines)
                         if _compact(text) == key
                         and (document_id, candidate, i) not in existing_lines
                         and (document_id, candidate, i) not in claimed_headings
                         and not _NOT_APPLICABLE.search(text.strip())),
                        None,
                    )
                    if found is not None:
                        heading = (document_id, candidate, found)
                        break
            if heading:
                break
        if heading is None:
            continue
        claimed_headings.add(heading)
        candidates.append((heading, entry))
    candidates.sort(key=lambda pair: pair[0])
    nodes, seq = [], 0
    for idx, (heading, entry) in enumerate(candidates):
        document_id, page, line = heading
        pages = by_id[document_id]['pages']
        evidence_pages = [e['page'] for e in entry['evidence'] if e['document_id'] == document_id and e['page'] >= page]
        last = max(evidence_pages, default=page)
        next_point = (
            (candidates[idx + 1][0][1], candidates[idx + 1][0][2])
            if idx + 1 < len(candidates) and candidates[idx + 1][0][0] == document_id
            else None
        )
        windows = _partition_form_windows(
            document_id, pages, page, line, last,
            next_point=next_point, existing_lines=existing_lines,
            format_pages=format_pages, page_edges=page_edges,
        )
        if not windows:
            continue
        seq += 1
        while f'submission-{seq}' in existing_ids:
            seq += 1
        node_id = f'submission-{seq}'
        existing_ids.add(node_id)
        nodes.append({'node': {'id': node_id, 'parent_id': None, 'response_kind': 'form',
                               'name': entry['name'],
                               'heading': {'document_id': document_id, 'page': page, 'line': line},
                               'body_windows': windows},
                      'point': heading, 'conflict': entry['conflict'], 'role': roles.get(document_id)})
    return nodes


def add_submission_forms(plan, documents, items, format_pages):
    """Insert candidate forms in source order. Returns their names; placement decides whether each stays."""
    extra = submission_form_nodes(documents, plan, items, format_pages)
    if not extra:
        return plan, []
    plan = deepcopy(plan)
    entries = plan['composition']['entries']
    items_in_scope = plan['scopes'][0]['items']
    for added in sorted(extra, key=lambda item: item['point']):
        # BUG-339: keep outside-format submissions after the bid-format chapter rather than
        # jumping ahead of the cover and first tender chapter by raw PDF page number.
        plan['nodes'].append(added['node'])
        if added['conflict'] is not None:
            position = len(entries)
            entries.insert(position, {'name': deepcopy(added['node']['heading'])})
            items_in_scope.append({'node_id': added['node']['id'], 'entry': position, 'depth': 'self',
                                   'presentation': 'section', 'clause': []})
        else:
            items_in_scope.append({'node_id': added['node']['id'], 'entry': None, 'depth': 'self',
                                   'presentation': 'section', 'clause': []})
        original = added['conflict']
        if original is not None:
            point, heading = original['heading'], added['node']['heading']
            plan.setdefault('skipped_item_issues', []).append({
                'code': 'outline_directory_format_conflict',
                'detail': f"「{added['node']['name']}」同时出现在投标文件格式（文档 {point['document_id']}）第 {point['page'] + 1} 页"
                          f"和{_ROLE_LABEL[added['role']]}（文档 {heading['document_id']}）第 {heading['page'] + 1} 页，"
                          '各章均保留，请核定以哪份为准。'})
    # Conflicts are not outside-format candidates: they stay even when no item is placed in them.
    return plan, [added['node']['name'] for added in extra if added['conflict'] is None]


def placement_positions(outline, outside_format=()):
    positions = {}
    chapters = list(_chapters(outline['chapters'], skip_covers=True))
    targets = [t for _, chapter, _ in chapters for t in chapter.get('targets', [])]
    reserved = {t['target_id'] for t in targets}
    related = {}
    for target in targets:
        if not target.get('manual_fill') and 'knowledge' in (target.get('support_origins') or ['knowledge']):
            for origin in target.get('related_target_ids') or []:
                related.setdefault((origin, target['kind']), []).append(target['target_id'])
    pending = [issue for issue in outline.get('issues', []) if issue.get('code') in PENDING_OUTLINE_ISSUE_CODES
               or issue.get('code') == 'outline_target_excluded']
    protected = {issue.get('target_id') for issue in pending if issue.get('target_id')}
    pending_chapters = {issue['chapter_id'] for issue in pending if issue.get('chapter_id') and not issue.get('target_id')}
    for path, chapter, note in chapters:
        local_ids = {t['target_id'] for t in chapter.get('targets', [])}
        for target in chapter.get('targets', []):
            key = f't{len(positions) + 1}'
            position = {'target': target, 'title_path': list(path), 'kind': target['kind'],
                        'opening': _compact(target.get('purpose', ''))[:_OPENING],
                        'outside_format': path[0] in outside_format}
            origin = target['target_id']
            if (not note and chapter.get('chapter_id') not in pending_chapters and origin not in protected
                    and target.get('manual_fill') is True and target.get('support_origins') == ['tender']
                    and not any(target.get(field) for field in (
                        'template_refs', 'response_table', 'response_form_pending', 'credential_response_replaced',
                        'source_body_contract', 'pending_line', 'unread_image', 'attachment_applicability_pending'))):
                choices = {}
                for suffix, kind in _EVIDENCE_KINDS.items():
                    prior = related.get((origin, kind), [])
                    destination = f'{origin}:{suffix}'
                    if len(prior) == 1 and prior[0] in local_ids and prior[0] not in protected:
                        choices[f'{key}:{suffix}'] = prior[0]
                    elif not prior and destination not in reserved:
                        choices[f'{key}:{suffix}'] = destination
                if choices:
                    position['evidence_targets'] = choices
            positions[key] = position
    return positions


def placement_payload(positions, items, ids):
    payload = {'operation': PLACEMENT_OPERATION,
               'positions': [{'id': key, 'title_path': pos['title_path'], 'kind': pos['kind'],
                              'opening': pos['opening'], **({'origin': 'outside_format'} if pos['outside_format'] else {})}
                             for key, pos in positions.items()],
               'requirements': [{'id': key, **items[key]['semantic']} for key in ids]}
    choices = {}
    for suffix in _EVIDENCE_KINDS:
        allowed = [key for key, pos in positions.items() if f'{key}:{suffix}' in pos.get('evidence_targets', {})]
        if allowed:
            choices[suffix] = 'all' if len(allowed) == len(positions) else allowed
    if choices:
        payload['evidence_targets'] = choices
    return payload


def _destinations(positions):
    evidence = {choice for position in positions.values() for choice in position.get('evidence_targets', ())}
    return positions.keys() | NOT_REQUIRED.keys() | evidence


def _output_fits(budget, ids, positions):
    widest = max(_destinations(positions), key=len)
    bound = len(json.dumps({'placements': [[key, widest] for key in ids]}, separators=(',', ':')).encode())
    return bound < budget.output_reserve_for(AuthoringTask.ITEM_PLACEMENT, tokenized=budget.tokenizer is not None)


def _placement_input_tokens(budget, payload):
    from docreader.tender.authoring.pipeline import _request

    measured = budget.require_request(
        _request(budget, AuthoringTask.ITEM_PLACEMENT, payload), AuthoringTask.ITEM_PLACEMENT)
    return measured["input_tokens"], measured["effective_input_budget_tokens"]


def plan_batches(budget, positions, items, fits):
    """Greedy source-order batches that stay within half the input window and the output reserve.

    BUG-333: an item that does not fit even alone with the position catalogue is returned unsent.
    A single item that fits the full window is still sent; only growing a batch stops at half.
    """
    def payload_ok(ids):
        return (len(ids) <= PLACEMENT_BATCH_ITEMS and fits(placement_payload(positions, items, ids))
                and _output_fits(budget, ids, positions))

    def within_half(ids):
        if not payload_ok(ids):
            return False
        if len(ids) <= 1:
            return True
        used, limit = _placement_input_tokens(budget, placement_payload(positions, items, ids))
        return used <= int(limit * PLACEMENT_BATCH_INPUT_FRACTION)

    keys = list(items)
    batches, unsent, index = [], [], 0
    while index < len(keys):
        chunk = keys[index:index + PLACEMENT_BATCH_ITEMS]
        if within_half(chunk):
            batches.append(chunk)
            index += len(chunk)
            continue
        if not payload_ok(chunk[:1]):
            unsent.append(chunk[0])
            index += 1
            continue
        low, high = 1, len(chunk) - 1
        while low < high:
            mid = (low + high + 1) // 2
            if within_half(chunk[:mid]):
                low = mid
            else:
                high = mid - 1
        batches.append(chunk[:low])
        index += low
    return batches, unsent


def decode_placements(raw, ids, positions):
    def reject(detail):
        raise ModelContractError([{'path': ['placements'], 'code': 'item_placement_invalid', 'detail': detail}])

    try:
        parsed = ItemPlacementResponse.model_validate(raw).model_dump()
    except ValidationError as error:
        raise ModelContractError([{'path': list(e['loc']), 'code': e['type'], 'detail': e['msg']}
                                  for e in error.errors(include_input=False)]) from None
    seen = {}
    destinations = _destinations(positions)
    for identity, value in parsed['placements']:
        if identity not in ids or identity in seen:
            reject('每个本批事项 ID 恰好出现一次，不能有本批以外的 ID。')
        if isinstance(value, str) and value.strip().lower() == 'null':
            value = None
        if value is not None and value not in destinations:
            reject('右值只能是本批位置 ID、规定的理由代码或 null。')
        seen[identity] = value
    if seen.keys() != set(ids):
        reject('本批每个事项都要回一行。')
    return seen


def bind_placements(outline, positions, items, decided):
    """Write accepted placements into the outline; pending items stay out for the ledger."""
    outline = deepcopy(outline)
    existing = {target['target_id'] for _, target in _walk(outline['chapters'])}
    assigned = {}
    new_slots = {}
    placed_refs = set()
    excluded = {}
    pending_evaluation = []
    for key, item in items.items():
        if key not in decided:
            continue
        value = decided[key]
        ref = deepcopy(item['rule_ref'])
        position, _, suffix = (value or '').partition(':')
        if position in positions:
            origin = positions[position]['target']['target_id']
            destination = positions[position]['evidence_targets'][value] if suffix else origin
            assigned.setdefault(destination, []).append(ref)
            placed_refs.add(rule_ref_key(ref))
            if suffix and destination not in existing:
                new_slots.setdefault(origin, {})[suffix] = destination
        elif value == 'document_wide':
            outline.setdefault('constraint_rule_refs', []).append(ref)
        elif value == 'evaluation':
            pending_evaluation.append(ref)
        elif value in NOT_REQUIRED:
            excluded.setdefault(value, []).append(ref)
    for _, chapter, _ in _chapters(outline['chapters']):
        bound = []
        for target in chapter.get('targets', []):
            identity = target['target_id']
            if target.get('rule_refs') or identity in assigned:
                target['rule_refs'] = [ref for ref in target.get('rule_refs', []) if rule_ref_key(ref) not in placed_refs]
                target['rule_refs'].extend(assigned.get(identity, ()))
            bound.append(target)
            for suffix, destination in new_slots.get(identity, {}).items():
                kind = _EVIDENCE_KINDS[suffix]
                purpose = (f"{chapter['title']}：按关联条款所述用途附原件并核对所需字段。" if kind == 'attachment'
                           else f"{chapter['title']}：依据企业资料逐项回应关联要求并注明出处。")
                bound.append(knowledge_answer(target, assigned[destination], kind=kind, purpose=purpose))
        chapter['targets'] = bound
    for code, refs in excluded.items():
        outline['issues'].append({'code': 'outline_rule_excluded', 'rule_refs': refs,
                                  'detail': f'事项归属：{NOT_REQUIRED[code]}'})
    if pending_evaluation:
        outline['issues'].append({'code': 'outline_rule_unassigned', 'rule_refs': pending_evaluation,
                                  'detail': EVALUATION_PENDING_DETAIL})
    # A candidate form outside the bid-format chapter stays only if an item is placed in it.
    outline['chapters'] = [chapter for chapter in outline['chapters'] if not any(
        value['outside_format'] and value['title_path'][0] == chapter['title'] for value in positions.values())
        or any(target.get('rule_refs') for _, target in _walk([chapter]))]
    return outline


async def place_items(outline, items, budget, execute, ask, fits, outside_format=()):
    """One logical request per batch. A failed batch leaves its items pending."""
    keyed = {f'r{number}': row for number, row in enumerate(items, start=1)}
    positions = placement_positions(outline, set(outside_format))
    if not keyed or not positions:
        return outline, {'batches': 0, 'failed': 0}
    batches, unsent = await asyncio.to_thread(plan_batches, budget, positions, keyed, fits)

    async def one(ids):
        payload = placement_payload(positions, keyed, ids)
        try:
            return await ask(execute, budget, AuthoringTask.ITEM_PLACEMENT, payload,
                             lambda raw: decode_placements(raw, ids, positions))
        except (ModelWorkUnitExhausted, ModelBudgetError):
            return None

    from docreader.tender.authoring.pipeline import _plan

    await _plan(execute, AuthoringTask.ITEM_PLACEMENT, len(batches), 'item-placement')
    results = await asyncio.gather(*(one(ids) for ids in batches))
    decided = {key: value for result in results if result for key, value in result.items()}
    bound = bind_placements(outline, positions, keyed, decided)
    failed = [ids for ids, result in zip(batches, results) if result is None]
    pending = {key for ids in failed for key in ids} | set(unsent)
    if pending:
        bound['issues'].append({'code': 'outline_item_placement_failed', 'rule_refs': [
            deepcopy(keyed[key]['rule_ref']) for key in keyed if key in pending],
            'detail': '事项归属批次未被采纳或连同位置目录超出单次请求预算，相关事项留待核。'})
    return bound, {'batches': len(batches), 'failed': len(failed)}
