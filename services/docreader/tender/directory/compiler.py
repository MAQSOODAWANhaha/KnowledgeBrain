"""Compile a bid directory from locations in the registered tender documents.

The model may point at a document line and record adoption decisions. It does not
supply chapter titles, template text, sibling order, or a parent that the same
document's own contents can correct. A later amendment or clarification changes
the composition only when the plan cites a priority basis inside that document.
This compiler does not prove that two agreeing plans are complete.
"""

from copy import deepcopy
import hashlib
import json
import re
from re import compile as _compile

from docreader.tender.directory.contracts import (
    DirectoryDepth as DirectoryDepth,
    DirectoryPresentation as DirectoryPresentation,
    RequirementScope as RequirementScope,
    DirectoryPoint as DirectoryPoint,
    DirectoryWindow as DirectoryWindow,
    DirectorySubject as DirectorySubject,
    DirectoryNode as DirectoryNode,
    DirectoryEntry as DirectoryEntry,
    DirectoryComposition as DirectoryComposition,
    DirectoryItem as DirectoryItem,
    DirectoryScope as DirectoryScope,
    DirectoryExclusion as DirectoryExclusion,
    FormatBinding as FormatBinding,
    DirectoryPlan as DirectoryPlan,
    ReadingDirectoryPlan as ReadingDirectoryPlan,
    RequirementAssignment as RequirementAssignment,
    RequirementPlan as RequirementPlan,
    RequirementAdjudicationScope as RequirementAdjudicationScope,
    RequirementAdjudication as RequirementAdjudication,
    MaterialAssignment as MaterialAssignment,
    TableHeaderDecision as TableHeaderDecision,
    DirectoryAdjudicationAction as DirectoryAdjudicationAction,
    DirectoryAdjudication as DirectoryAdjudication,
    DirectoryChapterTitle as DirectoryChapterTitle,
    ResponseFormSelection as ResponseFormSelection,
    MaterialPlan as MaterialPlan,
    NativeMaterialPlan as NativeMaterialPlan,
    WorkKind as WorkKind,
    ClassificationItem as ClassificationItem,
    ClassificationPlan as ClassificationPlan,
    ParameterItem as ParameterItem,
    ParameterChapter as ParameterChapter,
    ParameterPlan as ParameterPlan,
)
from docreader.tender.directory.source_binding import (
    DirectoryPlanRejected as DirectoryPlanRejected,
    _Source,
    _apply_format_bindings,
    _attach_template_parts,
    _compact,
    _keys,
    _place_continuation_grids,
    _place_wrapped_grids,
    _point,
    _point_dict,
    _public_part,
    _segment_template_content,
    _source_rows,
    _template_identity,
    _window,
    _window_text,
)
from docreader.tender.directory.sources import (
    documents_from_frozen as documents_from_frozen,
    group_unread_images as group_unread_images,
    reading_payload as reading_payload,
)
from docreader.tender.status import DocumentRole


PARAMETER_SOURCE_CONTRACT = 'source_bound_parameter_tables_v1'


_ENUM = _compile(r'^\s*(?:第?[0-9]+|[一二三四五六七八九十]+)[、.．)\]]\s*|^\s*[（(][0-9一二三四五六七八九十]+[)）]\s*')
_CJK_GAP = _compile(r'(?<=[\u4e00-\u9fff])\s+(?=[\u4e00-\u9fff])')
_SPACE = _compile(r'\s+')
_LEADERS = frozenset('.\u2026\u00b7')
_REVISIONS = frozenset((DocumentRole.AMENDMENT, DocumentRole.CLARIFICATION))
_ROLE_LABEL = {DocumentRole.AMENDMENT: '补遗', DocumentRole.CLARIFICATION: '答疑'}
_PLAN = frozenset(('nodes', 'composition', 'scopes', 'excluded', 'source_only', 'format_bindings', 'reading_only_sources'))
_NODE = frozenset(('id', 'heading', 'body_windows', 'response_kind', 'subjects', 'content_start', 'parent_id', 'name',
                   'heading_lines'))
_SUBJECT = frozenset(('source', 'role'))
_COMPOSITION = frozenset(('priority_basis', 'entries'))
_ENTRY = frozenset(('name', 'excluded_by', 'heading_lines'))
_SCOPE = frozenset(('title', 'items'))
_ITEM = frozenset(('node_id', 'entry', 'depth', 'presentation', 'condition', 'clause'))
_EXCLUSION = frozenset(('node_id', 'source'))
_DEPTHS = frozenset(DirectoryDepth)
_PRESENTATIONS = frozenset(DirectoryPresentation)


def outline_from_compiled(snapshot, compiled, *, artifacts=None):
    """Turn one compiled directory into an outline. Titles and template text stay verbatim."""
    from docreader.tender.schema import AuthoringOutline

    node_map = {}
    chapters = _assign_ids(_nest(compiled['chapters'], source_nodes=node_map))
    native_issues = (_bind_parameter_tables(compiled, node_map)
                     if compiled.get('_parameter_source_contract') == PARAMETER_SOURCE_CONTRACT else [])
    source_issues = [*compiled['issues'], *native_issues]
    compiled['_source_issue_cases'] = {index: issue['requirement_case_id']
        for index, issue in enumerate(source_issues) if issue.get('requirement_case_id')}
    outline = {'schema_version': 2, 'authoring_input': snapshot,
               'chapters': chapters,
               'issues': [{'code': issue['code'], 'detail': issue['detail'], 'rule_refs': [],
                           **({'source_evidence_ref': issue['source_evidence_ref']} if issue.get('source_evidence_ref') else {}),
                           **({'target_id': issue['target_id']}
                              if issue['code'] in {'outline_directory_response_form_decision',
                                                   'outline_directory_response_form_row_roles'} else {})}
                          for issue in source_issues]}
    from docreader.tender.source_presentation import collect_source_renderings
    from docreader.tender.authoring_coverage import attach_knowledge_answer_slots
    collect_source_renderings(chapters, compiled)
    attach_knowledge_answer_slots(outline)
    return AuthoringOutline.model_validate(outline).model_dump()


def authoring_outline(snapshot, plans, documents):
    return outline_from_compiled(snapshot, compile_plans(plans, documents))


def requirement_blocks(documents, limit=600):
    """Pack whole pages. A page is never split, even when it is longer than the limit."""
    blocks, current, count = [], [], 0

    def flush():
        nonlocal current, count
        if current:
            blocks.append(current)
            current, count = [], 0

    for document in documents:
        for number, page in enumerate(document['pages']):
            size = len(page.splitlines())
            if current and count + size > limit:
                flush()
            current.append({'document_id': document['document_id'], 'page': number, 'lines': [
                {'line': line, 'text': text} for line, text in enumerate(page.splitlines())]})
            count += size
            if size >= limit:
                flush()
    flush()
    return blocks


def validate_requirement_windows(documents, assignments, block):
    """A requirement may join visible source windows, never guess unseen continuation lines."""
    source = _Source(documents)
    visible = {(page['document_id'], page['page'], line['line'])
               for page in block for line in page['lines']}
    for raw in assignments:
        for document_id, page, start, end in _requirement_windows(raw, source):
            if any((document_id, page, line) not in visible for line in range(start, end + 1)):
                raise DirectoryPlanRejected('requirement window is outside the supplied block')


def apply_requirements(compiled, documents, assignments, *, complete_basis=False):
    """Copy new requirements, keeping an adjudicated basis complete when requested."""
    source = _Source(documents)
    used = _used_lines(compiled)
    known = {chapter['id']: chapter for chapter in compiled['chapters']}
    covers = {identity for identity, chapter in known.items() if chapter.get('presentation') == DirectoryPresentation.COVER}
    obligation_owners = {identity: {(line['document_id'], line['page'], line['line'])
                                  for line in chapter.get('obligation_lines', [])}
                         for identity, chapter in known.items()}
    for raw in assignments:
        try:
            windows = _requirement_windows(raw, source)
            if len(windows) == 1 and not complete_basis:
                text = _requirement_text(source, raw, used)
            else:
                selected = {(document_id, page, line) for document_id, page, start, end in windows
                            for line in range(start, end + 1)}
                text = ('\n'.join(_window_text(source, window) for window in windows).strip()
                        if complete_basis or selected - used else '')
        except DirectoryPlanRejected as error:
            compiled['issues'].append({'code': 'outline_directory_requirement_rejected', 'detail': error.detail})
            continue
        if not text:
            continue
        selected = {(document_id, page, line) for document_id, page, start, end in windows
                    for line in range(start, end + 1)}
        full_rows = _source_rows(source, [dict(document_id=d, page=p, line=number)
            for d, p, start, end in windows for number in range(start, end + 1)])
        text_rows = full_rows if complete_basis or len(windows) > 1 else [r for r in full_rows
            if (r['document_id'], r['page'], r['line']) not in used]

        def append_requirement(chapter, value):
            rows = full_rows if value == '\n'.join(r['text'] for r in full_rows).strip() else text_rows
            origins = chapter.setdefault('_requirement_rows', [None] * len(chapter.get('requirements', [])))
            chapter.setdefault('requirements', []).append(value)
            origins.append(deepcopy(rows))

        def chapter_text(identity):
            owned = obligation_owners[identity]
            if selected <= owned:
                return ''
            if selected & owned:
                locations = '；'.join(f'{document_id}第{page + 1}页第{start + 1}-{end + 1}行'
                                     for document_id, page, start, end in windows)
                compiled['issues'].append({'code': 'outline_directory_requirement_overlap_unconfirmed',
                    'detail': f'“{known[identity]["title"]}”的要求与已承载组成义务部分同源，保留完整条款；'
                              f'{locations}；请在Word中核定并合并应答。'})
                return '\n'.join(_window_text(source, window) for window in windows).strip()
            return text

        ids = raw.get('chapter_ids') or []
        scope = raw.get('scope')
        if scope == RequirementScope.CHAPTER and len(ids) == 1 and ids[0] in known:
            if ids[0] in covers:
                compiled['issues'].append({'code': 'outline_directory_document_requirement', 'detail': text})
            else:
                value = chapter_text(ids[0])
                if value:
                    append_requirement(known[ids[0]], value)
        elif scope == RequirementScope.CHAPTERS and ids and all(identity in known for identity in ids):
            for identity in dict.fromkeys(ids):
                if identity in covers:
                    continue
                known[identity]['requirement_cover'] = True
                value = chapter_text(identity)
                if value:
                    append_requirement(known[identity], value)
            compiled['issues'].append({'code': ('outline_directory_document_requirement' if covers.intersection(ids)
                                               else 'outline_directory_shared_requirement'), 'detail': text})
        elif scope == RequirementScope.DOCUMENT:
            compiled['issues'].append({'code': 'outline_directory_document_requirement', 'detail': text})
        else:
            issue = {'code': 'outline_directory_requirement_unassigned', 'detail': text}
            _record_requirement_case(compiled, source, raw, windows, issue)
            compiled['issues'].append(issue)
    return compiled


def _record_requirement_case(compiled, source, raw, windows, issue):
    source_windows = [dict(zip(('document_id', 'page', 'start_line', 'end_line'), window))
                      for window in windows]
    source_text = '\n'.join(_window_text(source, window) for window in windows).strip()
    identity = json.dumps({'source_windows': source_windows, 'source_text': source_text},
                          ensure_ascii=False, sort_keys=True, separators=(',', ':'))
    case_id = 'requirement-' + hashlib.sha256(identity.encode('utf-8')).hexdigest()
    issue['requirement_case_id'] = case_id
    cases = compiled.setdefault('_requirement_cases', [])
    case = next((case for case in cases if case['id'] == case_id), None)
    if case is None:
        case = {'id': case_id, 'source_windows': source_windows, 'source_text': source_text,
                '_source_rows': _source_rows(source, [dict(document_id=d, page=p, line=number)
                    for d, p, start, end in windows for number in range(start, end + 1)]),
                'raw_assignment': deepcopy(raw), 'issue_indices': []}
        cases.append(case)
    case['issue_indices'].append(len(compiled['issues']))
    return case


def unplaced_tables(compiled, documents):
    """Locate unassigned native tables without copying their text into the request."""
    source = _Source(documents)
    claimed = {_template_identity(part) for chapter in compiled['chapters'] if not chapter.get('unplaced')
               for part in chapter.get('template_parts') or []}
    result = []
    for document in source.documents:
        for grid in document.get('grids') or []:
            part = source.template_part(document['document_id'], grid['unit_id'])
            page = grid.get('page')
            if part is None or _template_identity(part) in claimed or not isinstance(page, int):
                continue
            owners = document.get('line_units') or []
            if not 0 <= page < len(owners):
                continue
            lines = [index for index, unit in enumerate(owners[page]) if unit == grid['unit_id']]
            if lines:
                result.append({'document_id': document['document_id'], 'page': page,
                               'start_line': min(lines), 'end_line': max(lines)})
    return result


def _heading_point(chapter):
    heading = chapter.get('heading') or {}
    return heading.get('document_id'), heading.get('page'), heading.get('line')


def _stable_table_chapter(compiled, document_id, page, start_line, *, selected=None):
    """Place one source table from its position, not from a varying parent/child choice."""
    point = (document_id, page, start_line)
    chapters = [chapter for chapter in compiled['chapters'] if not chapter.get('unplaced')]
    holders = [chapter for chapter in chapters if any(
        (line.get('document_id'), line.get('page'), line.get('line')) == point for line in chapter.get('lines') or [])]
    if holders:
        return min(holders, key=lambda chapter: len(chapter.get('lines') or []))

    def choose(candidate):
        if selected is None:
            return candidate
        if selected.get('presentation') in {'cover', 'content'}:
            return None
        parents = {chapter['id']: chapter.get('parent_id') for chapter in chapters}
        if candidate is not None and _root(candidate['id'], parents) == _root(selected['id'], parents):
            return candidate
        return selected

    same = [chapter for chapter in chapters if _heading_point(chapter)[0] == document_id
            and all(isinstance(value, int) for value in _heading_point(chapter)[1:])]
    after = sorted((chapter for chapter in same if _heading_point(chapter)[1:] > (page, start_line)), key=_heading_point)
    if not after:
        return choose(None)
    following = after[0]
    parent_id = following.get('parent_id')
    siblings = [chapter for chapter in same if chapter.get('parent_id') == parent_id] if parent_id else []
    if parent_id and siblings and min(siblings, key=_heading_point)['id'] == following['id']:
        return choose(next((chapter for chapter in chapters if chapter['id'] == parent_id), following))
    previous = [chapter for chapter in siblings if _heading_point(chapter)[1:] < (page, start_line)]
    return choose(max(previous, key=_heading_point) if previous else following)


def apply_materials(compiled, documents, assignments, *, source_owner=False):
    """Copy non-template source into a chapter. Lines already carried are not repeated."""
    source = _Source(documents)
    known = {chapter['id']: chapter for chapter in compiled['chapters'] if not chapter.get('unplaced')}
    for raw in assignments:
        chapter = known.get(raw.get('chapter_id'))
        if chapter is None:
            compiled['issues'].append({'code': 'outline_directory_material_rejected', 'detail': 'material chapter is unknown'})
            continue
        try:
            used = _used_lines(compiled)
            text = _requirement_text(source, raw, used)
        except DirectoryPlanRejected as error:
            compiled['issues'].append({'code': 'outline_directory_material_rejected', 'detail': error.detail})
            continue
        if not text:
            continue
        refs = [{'document_id': raw['document_id'], 'page': raw['page'], 'line': line,
                 **({'unit_id': unit} if (unit := source.unit_at(raw['document_id'], raw['page'], line)) else {})}
                for line in range(raw['start_line'], raw['end_line'] + 1)
                if (raw['document_id'], raw['page'], line) not in used]
        temporary = {'lines': refs}
        _attach_template_parts([temporary], source)
        selected_units = {ref['unit_id'] for ref in refs if ref.get('unit_id')}
        complete_units = {part['source_ref']['unit_id'] for part in temporary.get('template_parts') or []}
        if selected_units - complete_units:
            compiled['issues'].append({'code': 'outline_directory_material_rejected',
                                       'detail': f'第{raw["page"] + 1}页的材料窗口未覆盖完整表格，保留原文并待核'})
        if complete_units:
            owner = _stable_table_chapter(compiled, raw['document_id'], raw['page'], raw['start_line'],
                                          selected=chapter if source_owner else None)
            if owner is None:
                compiled['issues'].append({'code': 'outline_directory_material_rejected',
                                           'detail': f'第{raw["page"] + 1}页的表没有落在已采用章节的原文范围内，未改挂到后文章节'})
                continue
            if owner is not chapter:
                compiled['issues'].append({'code': 'outline_directory_extra',
                                           'detail': f'第{raw["page"] + 1}页的表按原文位置归入“{owner["title"]}”'})
                chapter = owner
        _segment_template_content([temporary], source)
        segments = temporary.get('template_segments')
        if segments:
            chapter.setdefault('material_segments', []).extend(segments)
            moved = {_template_identity(part) for part in temporary.get('template_parts') or []}
            emptied = set()
            for other in compiled['chapters']:
                if other.get('unplaced') and any(_template_identity(part) in moved
                                                  for part in other.get('template_parts') or []):
                    other['template_parts'] = [part for part in other.get('template_parts') or []
                                               if _template_identity(part) not in moved]
                    if not other['template_parts']:
                        emptied.add(other['id'])
            compiled['chapters'][:] = [other for other in compiled['chapters'] if other['id'] not in emptied]
        else:
            chapter.setdefault('_material_rows', [None] * len(chapter.get('materials', []))).append(_source_rows(source, refs))
            chapter.setdefault('materials', []).append(text)
        chapter.setdefault('lines', []).extend(refs)
    return compiled


def _table_id(part):
    reference = part['source_ref']
    identity = (reference['source_index_ref']['sha256'], reference['unit_id'])
    return 'table-' + hashlib.sha256(json.dumps(identity).encode()).hexdigest()[:16]


def _bound_table_parts(compiled):
    for chapter in compiled['chapters']:
        if chapter.get('unplaced'):
            continue
        yield from chapter.get('template_parts') or []
        for field in ('template_segments', 'material_segments'):
            yield from (segment['part'] for segment in chapter.get(field) or [] if segment.get('part'))


def _source_tables(documents):
    tables = {}
    for document in documents:
        grids = {grid['unit_id']: grid for grid in document.get('grids') or []}
        for unit_id, part in (document.get('template_parts') or {}).items():
            grid = grids.get(unit_id, {})
            page = grid.get('page')
            if page is None:
                page = next((page for page, owners in enumerate(document.get('line_units') or [])
                             if unit_id in owners), None)
            identity = _table_id(part)
            tables.setdefault(identity, {'table_id': identity, 'document_id': document['document_id'],
                                         'page': page, 'unit_id': unit_id, 'grid': grid.get('grid')})
    return tables


def table_header_catalog(compiled, documents):
    """Offer complete already-bound native grids once, without adopting any new table."""
    from docreader.tender.authoring_view import _grid_view

    parts = list(_bound_table_parts(compiled))
    bound = {_table_id(part) for part in parts}
    known = {_table_id(part) for part in parts if part.get('header_row_count') is not None}
    return [{**table, 'grid': _grid_view(deepcopy(table['grid']))}
            for identity, table in _source_tables(documents).items()
            if identity in bound - known and table['grid']]


def validate_table_headers(catalog, decisions):
    known = {table['table_id']: table for table in catalog}
    selected = {}
    for decision in decisions:
        identity, count = decision['table_id'], decision['count']
        if identity not in known:
            raise DirectoryPlanRejected(f'table_headers contains an unknown table_id: {identity}')
        if identity in selected and selected[identity] != count:
            raise DirectoryPlanRejected(f'table_headers has contradictory counts for {identity}')
        grid = known[identity]['grid']
        if count is not None:
            if type(count) is not int or count < 0 or (count > 0 and count >= grid['row_count']):
                raise DirectoryPlanRejected(f'table_headers count is outside the source rows for {identity}')
            spans = ([(cell['row'], cell['row_span']) for cell in grid['cells']]
                     if 'cells' in grid else [(row, row_span) for row, _column, row_span, _col_span
                                             in grid['merged_cells']])
            if any(row < count < row + span for row, span in spans):
                raise DirectoryPlanRejected(f'table_headers count crosses a merged cell for {identity}')
        selected[identity] = count


def apply_table_headers(compiled, documents, catalog, decisions=(), *, failure=None):
    """Set display metadata on every source copy; unresolved source tables stay intact."""
    validate_table_headers(catalog, decisions)
    selected = {decision['table_id']: decision['count'] for decision in decisions}
    sources = _source_tables(documents)
    parts = list(_bound_table_parts(compiled))
    known = {}
    for part in parts:
        if part.get('header_row_count') is not None:
            known.setdefault(_table_id(part), set()).add(part['header_row_count'])
    unresolved = {}
    offered = {table['table_id'] for table in catalog}
    for part in parts:
        identity = _table_id(part)
        if part.get('header_row_count') is not None:
            continue
        if len(known.get(identity, ())) == 1:
            part['header_row_count'] = next(iter(known[identity]))
            continue
        count = selected.get(identity)
        if count is not None:
            part['header_row_count'] = count
            continue
        source = sources.get(identity, {'document_id': '来源文件待核', 'page': None,
                                        'unit_id': part['source_ref']['unit_id']})
        page = f'第{source["page"] + 1}页' if source['page'] is not None else '来源页待核'
        reason = failure or ('本轮材料归入后尚未判断' if identity not in offered else '模型未确认')
        unresolved[identity] = {'code': 'outline_directory_table_header_unconfirmed',
                               'detail': f'{source["document_id"]}{page}原表{source["unit_id"]}（{identity}）'
                                         f'重复标题行未确认：{reason}；在 Word 确认重复标题行后保存，'
                                         '并在本项处理结果栏登记。'}
    compiled['issues'].extend(unresolved.values())
    return compiled


def apply_classification(compiled, documents, items):
    source = _Source(documents)
    labels = {WorkKind.GOODS: '货物', WorkKind.SERVICE: '服务', WorkKind.WORKS: '工程', WorkKind.UNRESOLVED: '未能确定'}
    for raw in items:
        try:
            text = _requirement_text(source, raw, set())
        except DirectoryPlanRejected as error:
            compiled['issues'].append({'code': 'outline_directory_classification_rejected', 'detail': error.detail})
            continue
        if not text:
            continue
        kind = raw.get('kind')
        compiled['issues'].append({'code': 'outline_directory_classification',
                                   'detail': f'{labels.get(kind, kind)}：{text}'})
    return compiled


def sparse_page_issues(documents):
    """Only a physical page that is still under 20 characters after direct reading and OCR."""
    issues = []
    for document in documents:
        for page in document.get('unread_pages') or []:
            issues.append({'code': 'outline_directory_sparse_page',
                           'detail': f'{document["document_id"]}第{page + 1}页文字不足，需对照原件人工核对'})
    return issues


def _used_lines(compiled):
    return {(line['document_id'], line['page'], line['line'])
            for chapter in compiled['chapters'] for line in chapter.get('lines', [])}


def parameter_view(chapter, documents):
    """Numbered source lines for one long chapter. The model returns locations, not a copy."""
    pages = {document['document_id']: document['pages'] for document in documents}
    rows = []
    for ref in chapter.get('lines') or []:
        document_id, page, line = ref.get('document_id'), ref.get('page'), ref.get('line')
        try:
            text = pages[document_id][page].splitlines()[line]
        except (KeyError, IndexError, TypeError):
            continue
        rows.append({'document_id': document_id, 'page': page, 'line': line, 'text': text})
    return rows


def apply_parameters(compiled, documents, chapters):
    """Split a chapter's own long body from each item's content start through its end."""
    source = _Source(documents)
    source_contract = compiled.get('_parameter_source_contract')
    native_lines = _parameter_native_lines(source) if source_contract == PARAMETER_SOURCE_CONTRACT else {}
    expanded = set()
    for raw in chapters:
        parent = next((chapter for chapter in compiled['chapters'] if chapter['id'] == raw.get('chapter_id')), None)
        if parent is None:
            compiled['issues'].append({'code': 'outline_directory_parameter_rejected', 'detail': 'parameter chapter is unknown'})
            continue
        if len([line for line in parent.get('text', '').splitlines() if line.strip()]) < 25:
            compiled['issues'].append({'code': 'outline_directory_parameter_short',
                                       'detail': f'“{parent["title"]}”不足25行，不展开'})
            continue
        if parent['id'] in expanded:
            compiled['issues'].append({'code': 'outline_directory_parameter_rejected',
                                       'detail': 'parameter parent is repeated in the same plan'})
            continue
        expanded.add(parent['id'])
        used = {(line['document_id'], line['page'], line['line'])
                for child in compiled['chapters'] if child.get('parent_id') == parent['id']
                for line in [*child.get('lines', []), child.get('heading', {})]
                if all(field in line for field in ('document_id', 'page', 'line'))}
        children = []
        for index, item in enumerate(raw.get('items') or []):
            try:
                child = _parameter_child(parent, source, item, index, source_contract=source_contract)
                selected = {(line['document_id'], line['page'], line['line'])
                            for line in [*child['lines'], child['heading']]}
                overlap = selected & used
                if overlap:
                    document_id, page, line = min(overlap)
                    raise DirectoryPlanRejected(
                        f'parameter items overlap at {document_id} page {page} line {line}')
                if source_contract == PARAMETER_SOURCE_CONTRACT:
                    _prepare_parameter_tables(child, source, item, native_lines)
                children.append(child)
                used.update(selected)
            except DirectoryPlanRejected as error:
                compiled['issues'].append({'code': 'outline_directory_parameter_rejected', 'detail': error.detail})
        compiled['chapters'].extend(sorted(children, key=lambda child: source.position(*_heading(child))))
    return compiled


def note_missing_requirements(compiled):
    parents = {chapter.get('parent_id') for chapter in compiled['chapters']}
    for chapter in compiled['chapters']:
        if chapter['id'] in parents or chapter.get('requirements') or chapter.get('requirement_cover'):
            continue
        if chapter.get('obligations', '').strip() or chapter.get('presentation') in {DirectoryPresentation.CONTENT, DirectoryPresentation.COVER}:
            continue
        compiled['issues'].append({'code': 'outline_directory_requirement_missing',
                                   'detail': f'叶子章节“{chapter["title"]}”没有带来源的章节要求'})
    return compiled


_FORMAT_CHAPTER = re.compile(r'^第[0-9０-９一二三四五六七八九十百千]+章')
_FORMAT_ITEM = re.compile(
    r'^(?:(?P<annex>附件\s*[0-9０-９]+\s*[A-Za-z]?)|(?P<label>[一二三四五六七八九十百千]+、))')
_FORMAT_TOC = re.compile(r'[.．…]{3,}|…{2,}')


def _format_lines(documents):
    rows = []
    for document in documents or []:
        if document.get('role') not in (None, 'main'):
            continue
        for page, text in enumerate(document.get('pages') or []):
            for line, raw in enumerate(str(text).splitlines()):
                rows.append((document.get('document_id'), page, line, raw, raw.strip()))
    return rows


def _format_heading(text):
    compact = text.replace(' ', '').replace('\u3000', '')
    return compact == '投标文件格式' or (
        compact.endswith('投标文件格式') and _FORMAT_CHAPTER.match(text) is not None)


def _chapter_boundary(text):
    """A chapter heading. A sentence that only quotes 第X章 does not end the format section."""
    if not text or '投标文件格式' in text.replace(' ', '').replace('\u3000', ''):
        return False
    match = _FORMAT_CHAPTER.match(text)
    if match is None:
        return False
    rest = text[match.end():].strip(' \t')
    if any(mark in text for mark in ('。', '；', '，', '“', '”', '"')):
        return False
    if re.search(r'第\s*[0-9０-９]', rest):
        return False
    return len(rest) <= 24


def _format_item(text, raw):
    """A format-list line used only to find the bid-format section. It is not a chapter rule."""
    if not text or _FORMAT_TOC.search(raw) or '。' in text:
        return False
    match = _FORMAT_ITEM.match(text)
    if match is None:
        return False
    rest = text[match.end():].strip(' \t：:')
    return bool(rest) and len(rest) <= 80


def _format_anchor(rows):
    anchors = [index for index, row in enumerate(rows) if _format_heading(row[4])]
    best, score = None, -1
    for index in anchors:
        count = 0
        for follow in rows[index + 1:]:
            if _chapter_boundary(follow[4]):
                break
            if _format_item(follow[4], follow[3]):
                count += 1
        if count >= score:
            best, score = index, count
    return best


_ANNEX_ONLY = re.compile(r'^附件\s*[0-9０-９]+\s*[A-Za-z]?\s*$')
_ANNEX_CODE = re.compile(r'^附件\s*([0-9０-９]+)\s*([A-Za-z]?)')
_SUBCODE_TITLE = re.compile(
    r'^(?P<name>.+?)(?:的格式|格式)?\s*[（(]\s*(?P<num>[0-9０-９]+)\s*(?P<letter>[A-Za-z]?)\s*[)）]\s*$')
_LABEL_NOTE = re.compile(
    r'（(?:本次不适用|如有|适用于[^）]*|投标人可根据[^）]*)）'
    r'|\((?:本次不适用|如有|适用于[^)]*|投标人可根据[^)]*)\)')
_VOLUME_LINE = re.compile(
    r'^(?:[0-9]+(?:\.[0-9]+)+\s*)?(?P<name>商务文件|技术文件|报价文件)(?:（[^）]{0,16}）)?(?:应包括)?')
_VOLUME_ITEM = re.compile(r'^[（(]\s*[0-9]+[）)]')
_VOLUME_CODE = re.compile(r'附件\s*([0-9０-９]+)\s*([A-Za-z]?)')
_METRIC = re.compile(r'万元|％|%')


def _join_wrapped_heading(rows, index):
    """Join a layout wrap. Stop once the line is already one complete file label."""
    parts = [rows[index][4]]
    if _ANNEX_ONLY.match(parts[0]):
        return parts[0], 1
    first_title = _single_form_title(parts[0])
    if first_title and not _unfinished_label(rows, index, first_title):
        return parts[0], 1
    step = 1
    while index + step < len(rows) and step < 4:
        if (rows[index + step][0] != rows[index][0]
                or rows[index + step][1] != rows[index][1]
                or rows[index + step][2] != rows[index][2] + step):
            break
        nxt = rows[index + step][4]
        prev = ''.join(parts)
        subcode_tail = (
            _SUBCODE_TITLE.match(nxt) is not None
            and not _FORMAT_ITEM.match(nxt)
            and not nxt.startswith('附件')
            and not _title_closed(prev)
            and not any(mark in prev for mark in '。；，：、')
            and not prev[:1].isdigit()
            and prev[:1] not in '（('
            and not _FORMAT_ITEM.match(prev)
            and len(prev) <= 24
            and _single_form_title(prev + nxt) is not None
        )
        if (not nxt or _chapter_boundary(nxt) or _format_heading(nxt)
                or _FORMAT_ITEM.match(nxt) or nxt.startswith('附件')
                or nxt[:1] in '0123456789（(注致' or '：' in nxt[:6]
                or (_single_form_title(nxt) and not subcode_tail)):
            break
        prev_title = _single_form_title(prev)
        if prev_title and not _unfinished_label(rows, index + step - 1, prev_title):
            break
        if prev.endswith(('。', '；')) or (_title_closed(prev) and not _unclosed(prev)):
            break
        if len(nxt) > 24 and not _unclosed(prev):
            break
        parts.append(nxt)
        step += 1
        joined_title = _single_form_title(''.join(parts))
        if joined_title and not _unfinished_label(rows, index + step - 1, joined_title):
            break
    return ''.join(parts), step


def _title_closed(text):
    return text.endswith(('表', '函', '书', '料', '式', '明', '议', '案', '件', '划', '）', ')'))


def _single_form_title(text):
    """A file name written on this line. A顿号 list after the label is a mapping, not one chapter."""
    if not text or _FORMAT_TOC.search(text):
        return None
    text = re.sub(r'[；;]+$', '', text.strip())
    if any(mark in text for mark in ('。', '；', '，', ';')):
        return None
    subcode = _SUBCODE_TITLE.match(text)
    if subcode and '、' not in subcode.group('name') and 1 < len(subcode.group('name')) <= 40:
        return subcode.group('name').strip()
    match = _FORMAT_ITEM.match(text)
    if match is None:
        return None
    rest = text[match.end():].strip(' \t：:')
    if not rest or '、' in rest or _ANNEX_ONLY.match(text):
        return None
    if rest.startswith(('（', '(')) and rest.endswith(('）', ')')):
        inner = rest[1:-1].strip()
        return inner if inner and '、' not in inner and '。' not in inner and len(inner) <= 30 else None
    core = _LABEL_NOTE.sub('', rest).strip()
    max_len = 45 if core.endswith(_COMPLETE_END) else 30
    if not core or '、' in core or _METRIC.search(core) or not 1 < len(core) <= max_len:
        return None
    return rest


def _line_code(text):
    """Annex or parenthetical form code. The code is a locator, not a title."""
    if not text:
        return None
    annex = _ANNEX_CODE.match(text.strip())
    if annex:
        return _digits(annex.group(1)), (annex.group(2) or '').upper()
    subcode = _SUBCODE_TITLE.match(re.sub(r'[；;]+$', '', text.strip()))
    if subcode:
        return _digits(subcode.group('num')), (subcode.group('letter') or '').upper()
    return None


def _digits(text):
    return int(text.translate(str.maketrans('０１２３４５６７８９', '0123456789')))


_TABLE_CAPTION = re.compile(r'表\s*(?P<name>[\u4e00-\u9fff]{2,20})\s*$')
_NAME_FRAGMENT = re.compile(r'(?=([\u4e00-\u9fff]{4,12}(?:证书|证明文件|证明|名单|截图)))')


def _annex_without_file_name(text):
    """附件号单独一行，或后面只有括号说明。文件名要到后文里找。"""
    if not text or not text.startswith('附件'):
        return False
    match = _ANNEX_CODE.match(text.strip())
    if match is None:
        return False
    rest = text.strip()[match.end():].strip()
    return not rest or (rest.startswith(('（', '(')) and rest.endswith(('）', ')')))


def _starts_annex(text):
    return bool(text) and text.startswith('附件') and _line_code(text) is not None


def _next_annex(section, index):
    while index < len(section) and not _starts_annex(section[index][4]):
        index += 1
    return index


def _resolve_annex_title(section, index, code):
    """Name a bare annex from its table caption or the words printed under the code."""
    end = _next_annex(section, index + 1)
    name, name_at = _following_file_name(section, index + 1)
    if (name and name_at is not None and name_at < end
            and not _TABLE_CAPTION.search(section[name_at][4] or '')):
        raw = section[name_at][4]
        if any(mark in raw for mark in '（(，,') or not _unfinished_label(section, name_at, name):
            return name, name_at
    caption = _table_caption(section, index, end, code)
    if caption:
        return caption
    for cursor in range(index + 1, end):
        prefix = _prefix_name(section[cursor][4])
        if prefix and _compact(prefix) in _compact(section[cursor][4]):
            return prefix, cursor
    best = None
    for cursor in range(index + 1, end):
        for match in _NAME_FRAGMENT.finditer(section[cursor][4] or ''):
            name = match.group(1)
            if not _usable_name(name) or name[0] in '入中的和或及被' or any(mark in name for mark in ('是否', '列入', '中', '的')):
                continue
            if best is None or len(name) > len(best[0]):
                best = name, cursor
    return best


def _table_caption(section, index, end, code):
    letter = code[1] if code else ''
    found = None
    for cursor in range(index + 1, end):
        text = section[cursor][4]
        match = _TABLE_CAPTION.search(text or '')
        if match is None:
            continue
        if letter and letter not in text:
            continue
        if not _usable_name(match.group('name')):
            continue
        found = match.group('name'), cursor
        break
    return found


def _usable_name(name):
    compact = ''.join(str(name).split())
    return len(compact) >= 2 and not compact.isdigit() and re.search(r'[\u4e00-\u9fff]', compact) is not None


def _prefix_name(text):
    if not text or text.startswith('附件') or '是否' in text or '。' in text or '；' in text:
        return None
    cut = re.split(r'[（(]', text, maxsplit=1)[0].strip()
    if cut and _usable_name(cut) and '、' not in cut and '，' not in cut and len(cut) <= 20:
        return cut
    return None


def _name_on_next_line(text):
    """The file name printed under a bare annex code, before the instruction."""
    if not text or text.startswith('附件') or any(mark in text for mark in ('。', '；')):
        return None
    cut = re.split(r'[（(，,]', text, maxsplit=1)[0].strip()
    if cut and '、' not in cut and 1 < len(cut) <= 36:
        return cut
    return None


def _label_key(title):
    key = _LABEL_NOTE.sub('', title)
    if key.endswith('的格式'):
        key = key[:-3]
    elif key.endswith('格式'):
        key = key[:-2]
    return re.sub(r'\s+', '', key)


def _volume_name(text):
    """A bid-volume heading. The sentence that merely lists every volume is not one."""
    stripped = text.strip()
    if stripped.startswith('投标文件应包括') or stripped.startswith('第一卷'):
        return None
    match = _VOLUME_LINE.match(stripped)
    if match is None:
        return None
    if not stripped[:1].isdigit() and '应包括' not in stripped:
        return None
    return match.group('name')


def _bid_volumes(documents):
    """商务文件、技术文件、报价文件，只在招标文件自己这样分册时才建立。"""
    rows = _format_lines(documents)
    groups, current = [], None
    for row in rows:
        name = _volume_name(row[4])
        if name:
            current = {'name': name, 'point': (row[0], row[1], row[2]), 'names': [], 'codes': set()}
            groups.append(current)
            _take_volume_items(row[4], current)
            continue
        if current is None:
            continue
        if re.match(r'^[0-9]+\.[0-9]+(\.[0-9]+)?\s', row[4]) and _volume_name(row[4]) is None:
            current = None
            continue
        if _VOLUME_ITEM.match(row[4]):
            _take_volume_items(row[4], current)
    # A later, more specific list replaces an earlier mention of the same volume.
    kept = {}
    for group in groups:
        kept[group['name']] = group
    return [kept[name] for name in ('商务文件', '技术文件', '报价文件') if name in kept]


def _take_volume_items(text, group):
    for match in _VOLUME_CODE.finditer(text):
        group['codes'].add((_digits(match.group(1)), (match.group(2) or '').upper()))
    body = _VOLUME_ITEM.sub('', text)
    body = re.sub(r'[（(](?:选填|如有|含)[^）)]*[）)]', '', body)
    body = re.sub(r'[（(]附件[^）)]*[）)]', '', body)
    for part in re.split(r'[、；]', body):
        part = re.sub(r'^[0-9]+(?:\.[0-9]+)*\s*', '', part)
        part = re.sub(r'^(?:商务文件|技术文件|报价文件)(?:应包括)?\s*[：:]?', '', part)
        name = part.strip(' ：:，,。')
        if name and 1 < len(name) <= 40 and '应包括' not in name:
            group['names'].append(name)


def _norm_item(name):
    key = _label_key(name)
    return key.replace('规格', '').replace('条款', '')


def _volume_for(form, volumes):
    if isinstance(form.get('key'), tuple) and form['key'][0] == 'req':
        if any(word in form['name'] for word in ('报价', '价格')) and '偏差' not in form['name']:
            return next((volume for volume in volumes if volume['name'] == '报价文件'), volumes[-1])
        return next((volume for volume in volumes if volume['name'] == '技术文件'), volumes[0])
    code = form.get('code')
    key = _norm_item(form['name'])
    for volume in volumes:
        if code and (code in volume['codes'] or (code[0], '') in volume['codes']):
            return volume
        for name in volume['names']:
            other = _norm_item(name)
            if key == other or (len(other) >= 4 and (key.endswith(other) or other.endswith(key))):
                return volume
    if form['name'].startswith('商务'):
        found = next((volume for volume in volumes if volume['name'] == '商务文件'), None)
        if found is not None:
            return found
    if any(word in form['name'] for word in ('报价', '价格')) and '偏差' not in form['name']:
        found = next((volume for volume in volumes if volume['name'] == '报价文件'), None)
        if found is not None:
            return found
    if any(word in form['name'] for word in ('技术', '规格', '服务方案', '实施团队', '需求理解', '质量标准', '服务计划', '售后', '培训', '部署', '实施')):
        found = next((volume for volume in volumes if volume['name'] == '技术文件'), None)
        if found is not None:
            return found
    return next((volume for volume in volumes if volume['name'] == '商务文件'), None)


_RESPONSE_TOPIC = ('供货', '备件', '参数', '规格', '偏差', '售后', '培训', '服务', '包装', '运输', '验收', '试验', '环境', '调试', '实施', '部署', '集成', '应急', '运维', '需求', '团队', '质保', '交付', '进度', '考核', '监理', '预装')
_RESPONSE_SKIP = ('投标人', '招标人', '如果', '应', '须', '见', '指', '本规范', '本章', '万元')
_RESPONSE_HEAD = re.compile(
    r'^(?:(?P<dot>[0-9]+(?:\.[0-9]+)*)[\s、.．]+|(?P<cn>[一二三四五六七八九十]+)、|(?P<plain>[0-9]+)、)\s*(?P<title>\S.{1,24})$'
)
_SCHEDULE_HEAD = re.compile(r'^技术附表\s*[A-Z]\s*(?P<title>[\u4e00-\u9fff].{1,18})$')


def _response_heading(text):
    """A short tender heading the bid must answer. Requirement sentences stay in the body."""
    stripped = text.strip()
    if not stripped or len(stripped) > 36 or any(mark in stripped for mark in '。；，：:*★/') or re.search(r'\s{2,}', stripped):
        return None
    schedule = _SCHEDULE_HEAD.match(stripped)
    numbered = _RESPONSE_HEAD.match(stripped)
    if schedule:
        title, number = schedule.group('title').strip(), None
    elif numbered:
        title = numbered.group('title').strip()
        number = tuple(int(part) for part in numbered.group('dot').split('.')) if numbered.group('dot') else None
    else:
        return None
    if not any(topic in title for topic in _RESPONSE_TOPIC) or any(word in title for word in _RESPONSE_SKIP):
        return None
    if '、' in title or any(word in title for word in ('计算', '公式', '得分', '评审', '代理服务费')):
        return None
    if not 4 <= len(title) <= 22:
        return None
    return title, number


def _response_forms(documents, existing):
    """Chapters for technical and service headings that the format list does not already name."""
    rows = _format_lines(documents)
    found = []
    for row in rows:
        parsed = _response_heading(row[4])
        if parsed is None:
            continue
        title, number = parsed
        key = _label_key(title)
        if any(_label_key(form['name']) == key or (len(key) >= 4 and len(_label_key(form['name'])) >= 4 and (key.endswith(_label_key(form['name'])) or _label_key(form['name']).endswith(key))) for form in existing):
            continue
        point = (row[0], row[1], row[2])
        found.append({'title': title, 'number': number, 'point': point, 'row': row})
    forms = []
    for index, item in enumerate(found):
        stop = found[index + 1]['point'] if index + 1 < len(found) and found[index + 1]['point'][0] == item['point'][0] else None
        windows, begun = [], False
        for doc, page, line, _raw, _text in rows:
            if doc != item['point'][0]:
                continue
            current = (doc, page, line)
            if not begun:
                if current != item['point']:
                    continue
                begun = True
            if stop is not None and current == stop:
                break
            if _chapter_boundary(_text) and current != item['point']:
                break
            if windows and windows[-1]['page'] == page and windows[-1]['end_line'] + 1 == line:
                windows[-1]['end_line'] = line
            else:
                windows.append({'document_id': doc, 'page': page, 'start_line': line, 'end_line': line})
            if sum(window['end_line'] - window['start_line'] + 1 for window in windows) >= 40:
                break
        point = item['point']
        forms.append({
            'name': item['title'], 'key': ('req', point), 'point': point, 'order_point': point,
            'list': False, 'slot': point, 'letter': '', 'index': 100000 + index, 'mark': None,
            'source': item['row'][4], 'body_from': point, 'code': None, 'fixed_windows': windows,
            'number': item['number'],
        })
    return forms


def _ensure_volumes(documents, volumes):
    if volumes:
        return volumes
    point = None
    for row in _format_lines(documents):
        if '投标文件的组成' in row[4] or _format_heading(row[4]):
            point = (row[0], row[1], row[2])
            break
    if point is None:
        return []
    return [{'name': name, 'point': point, 'names': [], 'codes': set(), 'synthetic': True}
            for name in ('商务文件', '技术文件', '报价文件')]


def bid_format_section(documents):
    """Lines after the bid-format heading, before the next chapter. No semantic selection."""
    return _format_section(_format_lines(documents))


def _format_section(rows):
    anchor = _format_anchor(rows)
    if anchor is None:
        return None
    section = []
    for row in rows[anchor + 1:]:
        if _chapter_boundary(row[4]):
            break
        section.append(row)
    return rows[anchor], section


def bid_format_sections(documents):
    """BUG-332: one bid-format section per registered document of any role, in registered order."""
    found = []
    for document in documents or []:
        rows = [(document.get('document_id'), page, line, raw, raw.strip())
                for page, text in enumerate(document.get('pages') or [])
                for line, raw in enumerate(str(text).splitlines())]
        section = _format_section(rows)
        if section is not None:
            found.append((document.get('role') or 'main', *section))
    return found


def bid_format_plan(documents):
    """Chapters whose file name is already on one tender line.

    附件编号和顿号清单是映射，这里不拆、不猜。那种对应交给模型选择原行。
    """
    found = bid_format_section(documents)
    if found is None:
        return None
    _anchor, section = found
    forms, index, number_slot, slot_heading_lines = [], 0, {}, {}
    while index < len(section):
        text, step = _join_wrapped_heading(section, index)
        code = _line_code(section[index][4]) or _line_code(text)
        if code:
            slot = (section[index][0], section[index][1], section[index][2])
            if code[0] not in number_slot:
                number_slot[code[0]] = slot
                slot_heading_lines[slot] = step
        if _annex_without_file_name(section[index][4]):
            resolved = _resolve_annex_title(section, index, code)
            if resolved:
                name, name_at = resolved
                forms.append(_form(name, code, section[name_at], index, number_slot,
                                   list_item=False, body_from=(section[index][0], section[index][1], section[index][2]),
                                   slot_heading_lines=slot_heading_lines))
                index = _next_annex(section, index + 1)
                continue
        title = _single_form_title(text)
        if title and (_in_metric_run(section, index) or _unfinished_label(section, index + step - 1, title)):
            title = None
        if title and step > 1 and _FORMAT_ITEM.match(text) and not _unclosed(section[index][4]):
            if not _LABEL_NOTE.sub('', title).strip().endswith(_COMPLETE_END):
                title = None
        row = section[index]
        if title:
            forms.append(_form(title, code, row, index, number_slot,
                               list_item=_list_heading(section, index + step),
                               heading_lines=step, source_text=text,
                               slot_heading_lines=slot_heading_lines))
        index += step
    if not forms:
        return None
    chosen, order = {}, []
    for form in forms:
        prior = next((key for key, existing in chosen.items() if _same_listed_form(existing, form)), None)
        if prior is None:
            order.append(form['key'])
            chosen[form['key']] = form
        else:
            chosen[prior] = _prefer_form(chosen[prior], form)
    order.sort(key=lambda key: (chosen[key]['slot'], chosen[key]['index']))
    volumes = _ensure_volumes(documents, _bid_volumes(documents))
    for extra in _response_forms(documents, chosen.values()):
        order.append(extra['key'])
        chosen[extra['key']] = extra
    if volumes:
        for key in order:
            volume = _volume_for(chosen[key], volumes)
            if volume is not None:
                chosen[key]['volume'] = volume
    by_position = sorted(chosen.values(), key=_form_start)
    stops = {id(form): _form_start(by_position[item + 1]) if item + 1 < len(by_position) else None
             for item, form in enumerate(by_position)}
    nodes, entries, adopted = [], [], []
    volume_ids = {}
    for volume in volumes:
        identity = f'volume-{volume["name"]}'
        volume_ids[volume['name']] = identity
        point = {'document_id': volume['point'][0], 'page': volume['point'][1], 'line': volume['point'][2]}
        windows = [] if volume.get('synthetic') else [{'document_id': point['document_id'], 'page': point['page'],
                                                       'start_line': point['line'], 'end_line': point['line']}]
        nodes.append({'id': identity, 'heading': point, 'parent_id': None, 'response_kind': 'form',
                      'name': volume['name'], 'body_windows': windows})
        entries.append({'name': point})
        adopted.append({'node_id': identity, 'entry': len(entries) - 1, 'depth': 'self', 'presentation': 'section', 'clause': []})
    number_ids = {}
    for key in order:
        form = chosen[key]
        document_id, page, line = form['point']
        identity = f'format-{len(nodes) + 1}'
        point = {'document_id': document_id, 'page': page, 'line': line}
        number = form.get('number')
        parent_number = number[:-1] if number and len(number) > 1 else None
        parent = number_ids.get(parent_number) if parent_number in number_ids else volume_ids.get((form.get('volume') or {}).get('name'))
        if number:
            number_ids[number] = identity
        node = {'id': identity, 'heading': point, 'parent_id': parent, 'response_kind': 'form', 'name': form['name']}
        if form.get('heading_lines', 1) > 1:
            node['heading_lines'] = form['heading_lines']
        node['body_windows'] = form['fixed_windows'] if form.get('fixed_windows') is not None else _form_windows(section, form, stops.get(id(form)))
        nodes.append(node)
        order_id, order_page, order_line = form['order_point']
        entry = {'name': {'document_id': order_id, 'page': order_page, 'line': order_line}}
        if form.get('order_heading_lines', 1) > 1:
            entry['heading_lines'] = form['order_heading_lines']
        entries.append(entry)
        adopted.append({'node_id': identity, 'entry': len(entries) - 1, 'depth': 'self', 'presentation': 'section', 'clause': []})
    first = chosen[order[0]]['point']
    return {'nodes': nodes,
            'composition': {'priority_basis': [{'document_id': first[0], 'page': first[1],
                                                 'start_line': first[2], 'end_line': first[2]}],
                            'entries': entries},
            'scopes': [{'items': adopted}], 'excluded': [], 'source_only': []}


def _form_start(form):
    return form.get('body_from') or form['point']


def _form_windows(section, form, stop):
    """Copy this form until the next form. A format-list line stays one heading."""
    document_id, page, line = form['point']
    if form['list']:
        return [{'document_id': document_id, 'page': page,
                 'start_line': line, 'end_line': line + form.get('heading_lines', 1) - 1}]
    start = _form_start(form)
    windows, begun = [], False
    for doc, number, index, _raw, _text in section:
        point = (doc, number, index)
        if not begun:
            if point != start:
                continue
            begun = True
        if stop is not None and point == stop:
            break
        if windows and windows[-1]['document_id'] == doc and windows[-1]['page'] == number and windows[-1]['end_line'] + 1 == index:
            windows[-1]['end_line'] = index
        else:
            windows.append({'document_id': doc, 'page': number, 'start_line': index, 'end_line': index})
    return windows


def _enum_mark(text):
    match = _FORMAT_ITEM.match(text or '')
    return match.group('label') if match is not None and match.group('label') else None


def _form(name, code, row, index, number_slot, *, list_item, body_from=None,
          heading_lines=1, source_text=None, slot_heading_lines=None):
    key = code if code else ('name', _label_key(name))
    point = (row[0], row[1], row[2])
    # The first time this annex number appears fixes the outline order. Subforms stay with it.
    slot = number_slot.get(code[0], point) if code else point
    order_heading_lines = (slot_heading_lines or {}).get(slot, heading_lines) if slot != point else heading_lines
    return {'name': name, 'key': key, 'point': point, 'order_point': slot, 'list': list_item,
            'slot': slot, 'letter': code[1] if code else '', 'index': index,
            'mark': _enum_mark(row[4]), 'source': source_text if source_text is not None else row[4],
            'body_from': body_from or point,
            'heading_lines': heading_lines, 'order_heading_lines': order_heading_lines}


def _same_listed_form(old, new):
    """目录「八、技术性能指标的详细描述」和正文「八、投标产品技术性能指标的详细描述」是同一章。"""
    if old['key'] == new['key']:
        return True
    if not old.get('mark') or old['mark'] != new.get('mark'):
        return False
    short, long = sorted((_label_key(old['name']), _label_key(new['name'])), key=len)
    return len(short) >= 8 and long.endswith(short)


def _prefer_form(old, new):
    """The format list fixes the order. The later template, when there is one, holds the body."""
    if old['list'] and not new['list']:
        chosen = new
    elif new['list'] and not old['list']:
        chosen = old
    else:
        chosen = new if new['index'] >= old['index'] else old
    earlier = old if old['index'] <= new['index'] else new
    name = _shorter_listed_name(old, new, chosen)
    return {**chosen, 'name': name, 'order_point': earlier['order_point'],
            'order_heading_lines': earlier.get('order_heading_lines', 1),
            'slot': earlier['slot'], 'index': earlier['index']}


def _shorter_listed_name(old, new, chosen):
    ranked = sorted((old, new), key=lambda form: len(_label_key(form['name'])))
    short = ranked[0]['name']
    if (_label_key(ranked[1]['name']).endswith(_label_key(short)) and len(_label_key(short)) >= 8
            and _compact(short) in _compact(chosen.get('source', ''))):
        return short
    return chosen['name']


_COMPLETE_END = ('文件', '资料', '证明', '方案', '计划', '声明', '简介', '情况', '内容', '描述', '理解', '附录', '函', '表', '书', '）', ')')


def _unfinished_label(section, index, title):
    """A long label that still continues on the next line is not a finished file name."""
    core = _LABEL_NOTE.sub('', title).strip()
    if len(core) <= 12 or core.endswith(_COMPLETE_END):
        return False
    cursor = index + 1
    while cursor < len(section) and not section[cursor][4]:
        cursor += 1
    if cursor >= len(section):
        return False
    nxt = section[cursor][4]
    if _FORMAT_ITEM.match(nxt) or nxt.startswith('附件') or nxt[:1] in '0123456789（(注致':
        return False
    return '：' not in nxt[:6]


def _in_metric_run(section, index):
    """一、注册资金万元这一类连排指标不是投标文件。"""
    if not _enum_label(section[index][4]):
        return False
    group = []
    for step in (-1, 1):
        cursor = index
        while True:
            cursor += step
            if cursor < 0 or cursor >= len(section):
                break
            if not section[cursor][4]:
                continue
            if not _enum_label(section[cursor][4]):
                break
            group.append(cursor)
    group.append(index)
    return any(_METRIC.search(section[item][4]) for item in group)


def _enum_label(text):
    match = _FORMAT_ITEM.match(text or '')
    return match is not None and match.group('label')


def _following_file_name(section, index):
    while index < len(section) and not section[index][4]:
        index += 1
    if index >= len(section):
        return None, None
    return _name_on_next_line(section[index][4]), index


def _list_heading(section, index):
    """A heading packed against the next label is a list entry, not the form body."""
    while index < len(section) and not section[index][4]:
        index += 1
    return index < len(section) and _single_form_title(section[index][4]) is not None


def compile_plans(plans, documents):
    """Compile at most two plans. An illegal plan yields no directory."""
    if len(plans) > 2:
        return _empty('目录对照只接受两份计划，多出的计划不会参与表决')
    if not plans:
        return _empty('没有目录计划')
    compiled, rejected = [], []
    for index, plan in enumerate(plans, start=1):
        try:
            compiled.append(compile_directory(plan, documents))
        except DirectoryPlanRejected as error:
            rejected.append({'code': 'outline_directory_rejected', 'detail': f'计划{index}：{error.detail}'})
    if not compiled:
        chosen = {'chapters': [], 'issues': rejected}
    elif len(compiled) == 1:
        chosen = {**compiled[0], 'issues': [*rejected, *compiled[0]['issues']]}
    else:
        chosen = _choose(compiled[0], compiled[1], rejected, _Source(documents))
    if any('_reading_references' in value for value in compiled):
        chosen['_reading_references'] = []
        seen = set()
        for value in compiled:
            for point in value.get('_reading_references', []):
                origin = point['document_id'], point['page'], point['line']
                if origin not in seen:
                    chosen['_reading_references'].append(deepcopy(point))
                    seen.add(origin)
    return _note_conditions(chosen)


def _note_conditions(compiled):
    seen_details = {value.get('detail') for value in compiled['issues'] if value.get('code') == 'outline_directory_applicability_unconfirmed'}
    for chapter in compiled['chapters']:
        if chapter.get('condition'):
            detail = f'适用性待人工核定：{chapter["title"]}；{chapter["condition"]}'
            if detail not in seen_details:
                compiled['issues'].append({'code': 'outline_directory_applicability_unconfirmed', 'detail': detail})
                seen_details.add(detail)
    return compiled


def soften_directory_plan(plan):
    """Drop one adoption whose depth or presentation is not in the closed set.

    One invalid item must not discard the rest of the plan.
    """
    if not isinstance(plan, dict):
        return plan, []
    plan = {**plan}
    issues = []
    scopes = []
    for scope in plan.get('scopes') or []:
        if not isinstance(scope, dict):
            scopes.append(scope)
            continue
        scope = {**scope}
        kept = []
        for item in scope.get('items') or []:
            if isinstance(item, dict) and (item.get('depth') not in _DEPTHS or item.get('presentation') not in _PRESENTATIONS):
                issues.append({'code': 'outline_directory_extra', 'detail': '一条采用项的深度或呈现方式无效，已跳过'})
                continue
            kept.append(item)
        scope['items'] = kept
        scopes.append(scope)
    if 'scopes' in plan:
        plan['scopes'] = scopes
    return plan, issues


def compile_directory(plan, documents):
    plan, skipped = soften_directory_plan(plan)
    skipped = [*plan.pop('skipped_item_issues', []), *skipped]
    _keys(plan, _PLAN, 'directory plan')
    source = _Source(documents)
    nodes = _nodes(plan, source)
    reading = _reading_references(plan, source, nodes)
    composition = _composition(plan, source)
    parents = _parents(nodes, source)
    excluded = _excluded(plan, nodes, parents, source, composition)
    adopted = _adopt(plan, source, nodes, parents, composition, excluded)
    _decisions(nodes, adopted['seen'], excluded['ids'], plan.get('source_only', []))
    _validate_body_owners(adopted['chapters'])
    _attach_template_parts(adopted['chapters'], source, adopted['issues'])
    _place_continuation_grids(adopted['chapters'], source)
    _place_wrapped_grids(adopted['chapters'], source, adopted['issues'])
    _segment_template_content(adopted['chapters'], source)
    binding_issues = _apply_format_bindings(plan, source, adopted['chapters'])
    used_pages = {
        (ref['document_id'], ref['page'])
        for chapter in adopted['chapters']
        for ref in chapter.get('lines') or ()
    }
    source_issues = []
    for document in source.documents:
        for key in ('ocr_issues', 'source_review_issues'):
            for issue in document[key]:
                if issue.get('code') == 'outline_directory_literal_pending' and used_pages:
                    match = re.search(r'第(\d+)页', issue.get('detail', ''))
                    if match and (document['document_id'], int(match.group(1)) - 1) not in used_pages:
                        continue
                source_issues.append(issue)
    compiled = {'chapters': adopted['chapters'],
            'issues': [*adopted['issues'], *excluded['issues'], *binding_issues, *skipped,
                       *_revision_issues(source, nodes, composition), *source_issues]}
    if 'reading_only_sources' in plan:
        compiled['_reading_references'] = reading
    return _note_conditions(compiled)


def _reading_references(plan, source, nodes):
    reading = plan.get('reading_only_sources', [])
    if not isinstance(reading, list):
        raise DirectoryPlanRejected('reading_only_sources must be source points')
    seen, headings = set(), {node['heading'] for node in nodes.values()}
    for index, value in enumerate(reading):
        label = f'reading_only_sources[{index}]'
        if not isinstance(value, dict) or any(type(value.get(key)) is not int for key in ('page', 'line')):
            raise DirectoryPlanRejected(f'{label} must be a source line')
        point = _point(value, source, label)
        if point in seen or point in headings:
            raise DirectoryPlanRejected(f'{label} must be unique and cannot select a declared node')
        if not source.line(*point).strip():
            raise DirectoryPlanRejected(f'{label} must select nonempty source text')
        seen.add(point)
    return deepcopy(reading)


def _comparison_body(chapter, source):
    # Keep coordinates and unit-owned blanks; only empty prose lines are noise.
    refs = [ref for ref in chapter.get('lines', [])
            if ref.get('unit_id') or source.unit_at(ref['document_id'], ref['page'], ref['line'])
            or source.line(ref['document_id'], ref['page'], ref['line']).strip()]
    text = [line for line in chapter.get('text', '').splitlines() if line.strip()]
    return text, refs


def _choose(first, second, rejected, source):
    by_a = {_heading(chapter): chapter for chapter in first['chapters']}
    by_b = {_heading(chapter): chapter for chapter in second['chapters']}
    ids_a = {chapter['id']: chapter for chapter in first['chapters']}
    ids_b = {chapter['id']: chapter for chapter in second['chapters']}

    def structure(chapter, chapters, identities):
        return {'title': chapter['title'], 'parent_id': _parent_heading(chapter, chapters),
                'presentation': chapter['presentation'], 'group': _effective_group(chapter, identities),
                'group_heading': _effective_group(chapter, identities, 'group_heading'),
                'response_kind': chapter.get('response_kind', 'form'), 'subjects': chapter.get('subjects', [])}

    shared = by_a.keys() & by_b.keys()
    conflicts, text_diffs, differences = [], [], {}
    for key in shared:
        left, right = by_a[key], by_b[key]
        first_fields, second_fields = structure(left, by_a, ids_a), structure(right, by_b, ids_b)
        changed = {field: (value, second_fields[field]) for field, value in first_fields.items()
                   if value != second_fields[field]}
        structural = bool(changed)
        if _comparison_body(left, source) != _comparison_body(right, source):
            changed['body'] = (left.get('body_windows') or left.get('lines'),
                               right.get('body_windows') or right.get('lines'))
        for field in ('condition', 'obligations', 'obligation_lines'):
            if left.get(field) != right.get(field):
                changed[field] = left.get(field), right.get(field)
        differences[key] = changed
        if structural:
            conflicts.append(key)
        elif changed:
            text_diffs.append(key)
    if not conflicts and set(by_b) <= set(by_a):
        chosen = _superset(first, by_a.keys() - by_b.keys(), rejected)
    elif not conflicts and not text_diffs and set(by_a) <= set(by_b):
        chosen = _superset(second, by_b.keys() - by_a.keys(), rejected)
    else:
        chapters = list(first['chapters'])
        issues = [*rejected, *first['issues']]
        identified = {chapter['id']: chapter for chapter in second['chapters']}
        extra_keys = sorted(set(by_b) - set(by_a))
        omitted = {}
        extra_ids, used_ids = {}, {chapter['id'] for chapter in chapters}
        for key in extra_keys:
            original = identity = by_b[key]['id']
            while identity in used_ids:
                identity += ':extra'
            extra_ids[original] = identity
            used_ids.add(identity)
            for owned in chapters:
                try:
                    _validate_body_owners([owned, by_b[key]])
                except DirectoryPlanRejected as error:
                    omitted[original] = owned, error.detail
                    break
        for key in sorted(conflicts):
            issues.append({'code': 'outline_directory_conflict',
                           'detail': _conflict_detail(by_a[key], by_b[key], by_a, by_b, differences[key])})
        for key in extra_keys:
            extra = {**by_b[key]}
            blocked = extra['id']
            while blocked in identified and blocked not in omitted:
                blocked = identified[blocked].get('parent_id')
            if blocked in omitted:
                owned, reason = omitted[blocked]
                ranges = '；'.join(f'{document_id} page {page} lines {start}-{end}'
                                  for document_id, page, start, end in extra.get('body_windows') or [])
                if not ranges:
                    heading = extra['heading']
                    ranges = f'{heading["document_id"]} page {heading["page"]} line {heading["line"]}（仅标题）'
                overlap = f'候选“{identified[blocked]["title"]}”与已承载章“{owned["title"]}”正文重叠'
                parent = '；所属候选父章未并入，子章不推断改挂' if blocked != extra['id'] else ''
                issues.append({'code': 'outline_directory_extra_unconfirmed',
                               'detail': f'另一份计划“{extra["title"]}”未并入；{overlap}{parent}；'
                                         f'完整候选范围（如有独有部分也不裁剪）保留原计划：{ranges}；{reason}；待人工确认'})
                continue
            extra['id'] = extra_ids[extra['id']]
            parent = identified.get(extra.get('parent_id'))
            parent_key = _heading(parent) if parent is not None else None
            if parent_key in by_a and parent_key not in conflicts:
                extra['parent_id'] = by_a[parent_key]['id']
                issues.append({'code': 'outline_directory_extra',
                               'detail': f'另一份计划多出“{extra["title"]}”，已挂在已一致的父章下'})
            elif extra.get('parent_id') in extra_ids:
                extra['parent_id'] = extra_ids[extra['parent_id']]
                issues.append({'code': 'outline_directory_extra',
                               'detail': f'另一份计划多出“{extra["title"]}”，已挂在同一份计划的父章下'})
            else:
                extra['parent_id'] = None
                issues.append({'code': 'outline_directory_extra_unconfirmed',
                               'detail': f'另一份计划多出“{extra["title"]}”，未并入已确定的父子关系，请人工确认'})
            chapters.append(extra)
        chosen = {'chapters': chapters, 'issues': issues}
    for key in sorted(text_diffs):
        chosen['issues'].append({'code': 'outline_directory_conflict',
                                 'detail': _conflict_detail(by_a[key], by_b[key], by_a, by_b, differences[key])})
    chosen['_directory_candidates'] = deepcopy([first['chapters'], second['chapters']])
    return chosen


def _superset(chosen, missing, rejected):
    issues = [*rejected, *chosen['issues']]
    if missing:
        titles = '、'.join(f'“{chapter["title"]}”' for chapter in chosen['chapters'] if _heading(chapter) in missing)
        issues.append({'code': 'outline_directory_gap',
                       'detail': f'另一份计划未包含{titles}，已采用更完整的一份；两份都漏掉的内容不会被发现'})
    return {'chapters': chosen['chapters'], 'issues': issues}


def _validate_body_owners(chapters):
    owners, conflicts = {}, {}
    for chapter in chapters:
        if chapter.get('body_windows') is None:
            continue
        entry = chapter.get('entry')
        entry_key = (entry['document_id'], entry['page'], entry['line']) if entry else None
        for line in chapter.get('lines', []):
            point = line['document_id'], line['page'], line['line']
            prior = owners.setdefault(point, {})
            groups = prior.values() if entry_key is None else (prior.get(None, ()), prior.get(entry_key, ()))
            for previous_ids in groups:
                for previous_id in previous_ids:
                    conflicts.setdefault((previous_id, chapter['id']), point)
            prior.setdefault(entry_key, []).append(chapter['id'])
    if conflicts:
        detail = '; '.join(f'nodes {previous} and {current} overlap at {point[0]} page {point[1]} line {point[2]}'
                           for (previous, current), point in conflicts.items())
        raise DirectoryPlanRejected('duplicate body ownership: ' + detail +
                                    '; use one node with subjects, or distinct source submission entries')


def _ordered_scopes(plan, source, composition):
    scopes = list(plan.get('scopes', []))
    titles = []
    for scope in scopes:
        _keys(scope, _SCOPE, 'scope')
        if scope.get('title') is not None:
            titles.append(_point(scope['title'], source, 'scope title'))
    if composition['priority_basis'] or len({point[0] for point in titles}) != 1:
        return scopes

    def barrier(scope):
        return scope.get('title') is None or any(item.get('presentation') == 'cover'
                                               for item in scope.get('items', []))

    start = 0
    while start < len(scopes):
        if barrier(scopes[start]):
            start += 1
            continue
        end = start + 1
        while end < len(scopes) and not barrier(scopes[end]):
            end += 1
        scopes[start:end] = sorted(scopes[start:end], key=lambda scope: (scope['title']['page'], scope['title']['line']))
        start = end
    return scopes


def _adopt(plan, source, nodes, parents, composition, excluded):
    chapters, issues, seen = [], [], set()
    for node_id in plan.get('source_only', []):
        if node_id not in nodes:
            raise DirectoryPlanRejected(f'unknown source_only node {node_id}')
    for scope in _ordered_scopes(plan, source, composition):
        group = _scope_title(scope, source)
        group_heading = _point_dict(_point(scope['title'], source, 'scope title')) if scope.get('title') else None
        ordered, repeated = _ordered_items(scope, composition)
        issues.extend(repeated)
        for item in ordered:
            first = len(chapters)
            node_id = item.get('node_id')
            _adopt_item(item, parents.get(node_id) if node_id else None, group, source, nodes, parents,
                        composition, excluded['ids'], chapters, issues, seen, root=True, group_heading=group_heading)
            for chapter in chapters[first:]:
                if chapter.get('group') is not None and group_heading is not None:
                    chapter['group_heading'] = deepcopy(group_heading)
    return {'chapters': chapters, 'issues': issues, 'seen': seen}


def _adopt_item(item, parent_id, group, source, nodes, parents, composition, excluded_ids, chapters, issues, seen, *, root, group_heading=None):
    _keys(item, _ITEM, 'adoption')
    depth, presentation = item.get('depth'), item.get('presentation')
    if depth not in _DEPTHS or presentation not in _PRESENTATIONS:
        raise DirectoryPlanRejected('adoption depth or presentation is invalid')
    node_id = item.get('node_id')
    if presentation in (DirectoryPresentation.CONTENT, DirectoryPresentation.COVER) and depth != DirectoryDepth.SELF:
        raise DirectoryPlanRejected(f'{presentation} cannot have child chapters')
    if node_id is None:
        if item.get('entry') is None:
            issues.append({'code': 'outline_directory_extra', 'detail': '一条采用项没有来源节点，也没有组成条目，已跳过'})
            return
        _adopt_clause(item, parent_id, group if root else None, source, composition, chapters, seen)
        return
    if node_id in seen:
        chapter = next((chapter for chapter in chapters if chapter['id'] == node_id), {})
        condition = _condition(item, source)
        covered = {(ref['document_id'], ref['page'], ref['line']) for ref in chapter.get('lines', [])}
        clause_lines = []
        clause = _obligations(item, None, source, covered, source_lines=clause_lines)
        title = nodes.get(node_id, {}).get('title') or node_id
        if condition:
            if chapter and not chapter.get('condition'):
                chapter['condition'] = condition
                chapter['condition_windows'] = [deepcopy(item['condition'])]
            elif condition != chapter.get('condition'):
                issues.append({'code': 'outline_directory_conflict',
                               'detail': f'来源节点“{title}”重复采用的适用条件待核；保留先值：'
                                         f'{chapter.get("condition") or "未选择"}；后选条件：{condition}'})
        if clause and clause != chapter.get('obligations', ''):
            issues.append({'code': 'outline_directory_conflict',
                           'detail': f'来源节点“{title}”重复采用的补充义务待核，未自动合并：{clause}'})
        issues.append({'code': 'outline_directory_name',
                       'detail': f'来源节点“{nodes.get(node_id, {}).get("title") or node_id}”被重复采用，保留先出现的位置'})
        return
    if node_id in excluded_ids:
        raise DirectoryPlanRejected(f'source node {node_id} is both adopted and excluded')
    if node_id not in nodes:
        raise DirectoryPlanRejected(f'unknown adopted node {node_id}')
    if depth == 'subtree':
        _push_node(item, node_id, parent_id, group if root else None, source, nodes, composition, chapters, issues, seen)
        for child in _children(node_id, parents, nodes, excluded_ids):
            _adopt_item({**item, 'node_id': child, 'entry': None, 'clause': [], 'condition': None, 'depth': 'subtree'},
                        node_id, None, source, nodes, parents, composition, excluded_ids, chapters, issues, seen, root=False)
        return
    folded = [node_id]
    for folded_id in folded:
        if folded_id in seen:
            issues.append({'code': 'outline_directory_name',
                           'detail': f'来源节点“{nodes[folded_id]["title"]}”已包含在先出现的章节中，不重复单列'})
            continue
        if folded_id in excluded_ids and folded_id != node_id:
            continue
        seen.add(folded_id)
    parts, copied = [], []
    for identity in folded:
        if identity not in seen:
            continue
        part, lines = _body(nodes[identity], source, nodes)
        if part:
            parts.append(part)
        copied.extend(lines)
    _push_chapter(item, nodes[node_id], parent_id, group if root else None, '\n'.join(parts), copied,
                  source, composition, chapters, issues)
    if depth == 'children':
        for child in _children(node_id, parents, nodes, excluded_ids):
            _adopt_item({'node_id': child, 'entry': None, 'depth': 'self', 'presentation': 'section',
                         'condition': None, 'clause': []}, node_id, None, source, nodes, parents, composition,
                        excluded_ids, chapters, issues, seen, root=False)


def _adopt_clause(item, parent_id, group, source, composition, chapters, seen):
    entry = item.get('entry')
    if entry is None:
        raise DirectoryPlanRejected('a clause item needs a composition entry')
    record = composition['entries'][entry]
    identity = f'clause-{entry + 1}'
    if identity in seen:
        raise DirectoryPlanRejected(f'composition entry {entry} is used twice')
    seen.add(identity)
    text = _obligations(item, record, source)
    chapters.append(_chapter(identity, record['title'], parent_id, item['presentation'], record['name'], record['name'],
                             text, text, _condition(item, source), group))
    chapters[-1]['condition_windows'] = [deepcopy(item['condition'])] if item.get('condition') else []
    chapters[-1]['clause_windows'] = deepcopy(item.get('clause', []))


def _push_node(item, node_id, parent_id, group, source, nodes, composition, chapters, issues, seen):
    if node_id in seen:
        issues.append({'code': 'outline_directory_name',
                       'detail': f'来源节点“{nodes[node_id]["title"]}”被重复采用，保留先出现的位置'})
        return
    seen.add(node_id)
    node = nodes[node_id]
    text, lines = _body(node, source, nodes)
    _push_chapter(item, node, parent_id, group, text, lines, source, composition, chapters, issues)


def _push_chapter(item, node, parent_id, group, text, lines, source, composition, chapters, issues):
    title = node['title']
    entry = item.get('entry')
    entry_point = None
    if entry is not None:
        record = composition['entries'][entry]
        entry_point = record['name']
        listed = record['title']
        if _compact(title) != _compact(listed):
            if _compact(title) in _compact(listed):
                pass
            elif _compact(listed) in _compact(title):
                stripped = _FORMAT_ITEM.sub('', title.strip(), count=1).strip()
                stripped = re.sub(r'^[（(][一二三四五六七八九十百千]+[）)]\s*', '', stripped).strip()
                if _compact(stripped) != _compact(listed):
                    title = listed
            else:
                issues.append({'code': 'outline_directory_name',
                               'detail': f'章节名称与组成清单不一致，请人工确认：采用原式标题“{title}”，投标文件组成写作“{listed}”'})
    elif _number_only(title):
        issues.append({'code': 'outline_directory_name_unconfirmed',
                       'detail': f'章节标题只有编号，未能从组成清单确认名称，暂用编号，请人工确认：{title}'})
    covered = ({(ref['document_id'], ref['page'], ref['line']) for ref in lines}
               if node.get('body_windows') is not None else set())
    # The composition name locates this instance; explicit windows define its extra obligations.
    obligation_lines, obligation_rows = [], []
    obligations = _obligations(item, None, source, covered, source_lines=obligation_lines,
                               source_rows=obligation_rows)
    chapter = _chapter(node['id'], title, parent_id, item['presentation'], node['heading'], entry_point,
                       text, obligations, _condition(item, source), group, lines)
    chapter['body_windows'] = node.get('body_windows')
    chapter['response_kind'] = node.get('response_kind', 'form')
    chapter['subjects'] = node.get('subjects', [])
    chapter['condition_windows'] = [deepcopy(item['condition'])] if item.get('condition') else []
    chapter['clause_windows'] = deepcopy(item.get('clause', []))
    chapter['_source_body_rows'] = _source_rows(source, lines)
    chapter['_source_obligation_rows'] = obligation_rows
    chapter['_source_condition_rows'] = _source_rows(source, [dict(document_id=d, page=p, line=number)
        for raw in chapter['condition_windows'] for d, p, start, end in [_window(raw, source, 'source condition')]
        for number in range(start, end + 1)])
    if obligation_lines and obligations.strip() != text.strip():
        chapter['obligation_lines'] = obligation_lines
    if entry is not None:
        chapter['listed_title'] = listed
        chapter['heading_title'] = node['title']
    chapters.append(chapter)


def _chapter(identity, title, parent_id, presentation, heading, entry, text, obligations, condition, group, lines=()):
    return {'id': identity, 'title': title, 'parent_id': parent_id, 'presentation': presentation,
            'heading': _point_dict(heading), 'entry': _point_dict(entry), 'text': text,
            'obligations': obligations, 'condition': condition, 'group': group, 'lines': list(lines)}


def _parents(nodes, source):
    parents = {node['id']: node['parent_id'] for node in nodes.values()}
    for parent in filter(None, parents.values()):
        if parent not in nodes:
            raise DirectoryPlanRejected(f'unknown parent node {parent}')
    roots = {node_id: _root(node_id, parents) for node_id in parents}
    for document in source.documents:
        entries = _contents(document['pages'])
        counts = {}
        for entry in entries:
            counts[entry['title']] = counts.get(entry['title'], 0) + 1
        located = {}
        for node in nodes.values():
            if node['heading'][0] != document['document_id']:
                continue
            title = _compact(node['title'])
            if counts.get(title) == 1 and title not in located:
                located[title] = node['id']
        for entry in entries:
            parent = entries[entry['parent']] if entry['parent'] is not None else None
            node_id = located.get(entry['title'])
            parent_id = located.get(parent['title']) if parent is not None else None
            if node_id is None or parent_id is None or roots[node_id] != roots[parent_id]:
                continue
            if not _creates_cycle(node_id, parent_id, parents):
                parents[node_id] = parent_id
    for node_id in parents:
        _root(node_id, parents)
    return parents


def _contents(pages):
    entries, stack = [], []
    for page in pages:
        stack = []
        for line in page.splitlines():
            title, indent = _contents_title(line)
            if title is None:
                continue
            while stack and stack[-1][0] >= indent:
                stack.pop()
            entries.append({'title': _compact(title), 'parent': stack[-1][1] if stack else None})
            stack.append((indent, len(entries) - 1))
    return entries


def _contents_title(line):
    trimmed = line.strip()
    body = trimmed.rstrip('0123456789').rstrip()
    if body == trimmed or not body:
        return None, None
    title = body.rstrip(''.join(_LEADERS) + ' \t')
    if sum(character in _LEADERS for character in body[len(title):]) < 3 or not title.strip():
        return None, None
    return title.strip(), len(line) - len(line.lstrip(' \t'))


def _subject_fragment(source, origin, role):
    """Match Chinese soft wraps while retaining their physical character span."""
    text = _window_text(source, origin)
    lines, skipped, offset = text.split('\n'), set(), 0
    chinese = r'[\u3400-\u4dbf\u4e00-\u9fff]'
    for index, line in enumerate(lines[:-1]):
        left, right = line.rstrip(' \t'), lines[index + 1].lstrip(' \t')
        if (left and right and re.fullmatch(chinese, left[-1]) and re.fullmatch(chinese, right[0])
                and source.unit_at(origin[0], origin[1], origin[2] + index) is None
                and source.unit_at(origin[0], origin[1], origin[2] + index + 1) is None):
            skipped.update(range(offset + len(left),
                offset + len(line) + 1 + len(lines[index + 1]) - len(right)))
        offset += len(line) + 1
    positions = [index for index in range(len(text)) if index not in skipped]
    normalized = ''.join(text[index] for index in positions)
    label = re.sub(rf'(?<={chinese})[ \t]*\n[ \t]*(?={chinese})', '', role)
    matches = []
    literal = text.find(role)
    if literal >= 0:
        last = literal + len(role)
        selected = [i for i in range(literal, last) if i not in skipped]
        matches.append((''.join(text[i] for i in selected), selected[0], selected[-1] + 1))
    found = normalized.find(label)
    if found >= 0:
        matches.append((label, positions[found], positions[found + len(label) - 1] + 1))
    if not matches:
        return None
    label, first, last = min(matches, key=lambda match: match[1:])
    def point(index):
        return origin[2] + text.count('\n', 0, index), index - text.rfind('\n', 0, index) - 1
    return label, point(first), point(last)


def _nodes(plan, source):
    nodes = {}
    for raw in plan.get('nodes', []):
        _keys(raw, _NODE, 'source node')
        node_id = raw.get('id')
        if not isinstance(node_id, str) or not node_id or node_id in nodes:
            raise DirectoryPlanRejected(f'duplicate or empty source node {node_id}')
        heading = _point(raw.get('heading'), source, f'source node {node_id} heading')
        line = _continued_heading(source, heading, raw.get('heading_lines'))
        name = raw.get('name')
        if name is not None and (not str(name).strip() or _compact(name) not in _compact(line)):
            if not str(node_id).startswith('volume-'):
                raise DirectoryPlanRejected(f'source node {node_id} name is not a fragment of its heading')
        title = _business_name(line)
        if isinstance(name, str) and name.strip() and (str(node_id).startswith('volume-') or _compact(name) in _compact(line)):
            title = name.strip()
        if not title:
            raise DirectoryPlanRejected(f'source node {node_id} heading has no business name')
        response_kind = raw.get('response_kind', 'form')
        if response_kind not in ('form', 'narrative', 'attachment'):
            raise DirectoryPlanRejected(f'source node {node_id} response_kind is invalid')
        subjects, seen_subjects = [], set()
        if not isinstance(raw.get('subjects', []), list):
            raise DirectoryPlanRejected(f'source node {node_id} subjects must be source selections')
        for selection in raw.get('subjects', []):
            _keys(selection, _SUBJECT, 'subject')
            origin = _window(selection.get('source'), source, 'subject source')
            role = selection.get('role')
            fragment = _subject_fragment(source, origin, role) if isinstance(role, str) and role.strip() else None
            if fragment is None:
                raise DirectoryPlanRejected('subject role must be an exact fragment of its source')
            role, first, last = fragment
            physical = origin[0], origin[1], first, last
            if physical in seen_subjects:
                raise DirectoryPlanRejected('duplicate subject source selection')
            seen_subjects.add(physical)
            subjects.append((source.position(origin[0], origin[1], first[0]), first[1],
                             {'source': dict(selection['source']), 'role': role}))
        subjects = [selection for _, _, selection in sorted(subjects, key=lambda value: value[:2])]
        body_windows = raw.get('body_windows')
        if body_windows is not None:
            if not isinstance(body_windows, list):
                raise DirectoryPlanRejected(f'source node {node_id} body_windows must be source windows')
            body_windows = [_window(window, source, f'source node {node_id} body window') for window in body_windows]
        content_start = raw.get('content_start')
        if content_start is not None:
            content_start = _point(content_start, source, f'source node {node_id} content_start')
            if content_start[0] != heading[0]:
                raise DirectoryPlanRejected(f'source node {node_id} content_start must be in the heading document')
            if content_start > heading:
                raise DirectoryPlanRejected(f'source node {node_id} content_start must not follow its heading')
        nodes[node_id] = {'id': node_id, 'heading': heading, 'title': title, 'content_start': content_start,
                          'body_windows': body_windows,
                          'response_kind': response_kind, 'subjects': subjects,
                          'parent_id': raw.get('parent_id')}
    for document_id in {node['heading'][0] for node in nodes.values()}:
        ordered = sorted((node for node in nodes.values() if node['heading'][0] == document_id), key=lambda node: node['heading'])
        for index, node in enumerate(ordered):
            if node['content_start'] is None:
                continue
            previous = ordered[index - 1]['heading'] if index else None
            if previous is not None and node['content_start'] <= previous:
                raise DirectoryPlanRejected(f'source node {node["id"]} content_start must not cross the preceding heading')
    return nodes


def _composition(plan, source):
    raw = plan.get('composition', {'priority_basis': [], 'entries': []})
    _keys(raw, _COMPOSITION, 'composition')
    entries = []
    for index, entry in enumerate(raw.get('entries', [])):
        _keys(entry, _ENTRY, 'composition entry')
        point = _point(entry.get('name'), source, f'composition entry {index}')
        title = _business_name(_continued_heading(source, point, entry.get('heading_lines')))
        if not title:
            raise DirectoryPlanRejected(f'composition entry {index} has no name')
        excluded_by = [_window(window, source, f'composition entry {index} exclusion') for window in entry.get('excluded_by', [])]
        entries.append({'name': point, 'title': title, 'excluded_by': excluded_by})
    documents = {entry['name'][0] for entry in entries}
    if len(documents) > 1:
        raise DirectoryPlanRejected('a composition list must stay inside one document')
    basis = [_window(window, source, 'priority basis') for window in raw.get('priority_basis', [])]
    if documents:
        identity = next(iter(documents))
        if source.by_id[identity]['role'] in _REVISIONS and not any(window[0] == identity for window in basis):
            raise DirectoryPlanRejected('a revision composition requires a priority basis in that document')
    return {'entries': entries, 'priority_basis': basis}


def _revision_issues(source, nodes, composition):
    cited = {node['heading'][0] for node in nodes.values()}
    cited.update(entry['name'][0] for entry in composition['entries'])
    cited.update(window[0] for window in composition['priority_basis'])
    issues = []
    for document in source.documents:
        if document['role'] in _REVISIONS and document['document_id'] not in cited:
            label = _ROLE_LABEL[document['role']]
            issues.append({'code': 'outline_directory_revision_unreviewed',
                           'detail': f'{document["document_id"]}是{label}，本次目录没有引用其中的优先依据，不自动改写组成'})
    return issues


def _ordered_items(scope, composition):
    """One composition entry keeps one list slot. A repeated citation keeps the chapter by its own heading."""
    collapsed, issues, seen = [], [], set()
    for item in scope.get('items', []):
        entry = item.get('entry')
        if entry is None:
            collapsed.append(item)
            continue
        if not isinstance(entry, int) or entry < 0 or entry >= len(composition['entries']):
            raise DirectoryPlanRejected(f'unknown composition entry {entry}')
        if entry in seen:
            title = composition['entries'][entry]['title']
            issues.append({'code': 'outline_directory_name',
                           'detail': f'组成条目“{title}”被重复引用，多出来的章节改按自身标题保留'})
            collapsed.append({**item, 'entry': None})
            continue
        seen.add(entry)
        collapsed.append(item)
    listed = [item.get('entry') for item in collapsed if item.get('entry') is not None]
    ordered = sorted(listed, key=lambda entry: composition['entries'][entry]['name'])
    upcoming = iter(ordered)
    result = []
    for item in collapsed:
        if item.get('entry') is None:
            result.append(item)
            continue
        entry = next(upcoming)
        result.append(next(candidate for candidate in collapsed if candidate.get('entry') == entry))
    return result, issues


def _excluded(plan, nodes, parents, source, composition):
    ids, issues, undecided = set(), [], []
    adopted_entries = {item.get('entry') for scope in plan.get('scopes', []) for item in scope.get('items', [])
                       if item.get('entry') is not None}
    for index, entry in enumerate(composition['entries']):
        if index in adopted_entries and entry['excluded_by']:
            raise DirectoryPlanRejected(f'composition entry {index} is both adopted and excluded')
        if index not in adopted_entries and not entry['excluded_by']:
            undecided.append(entry['title'])
        if entry['excluded_by']:
            basis = '；'.join(_window_text(source, window) for window in entry['excluded_by'])
            issues.append({'code': 'outline_directory_excluded', 'detail': f'原文排除 {entry["title"]}；依据：{basis}'})
    if undecided:
        raise DirectoryPlanRejected('composition entries without a decision: ' + '；'.join(undecided))
    for raw in plan.get('excluded', []):
        _keys(raw, _EXCLUSION, 'exclusion')
        node_id = raw.get('node_id')
        if node_id not in nodes:
            raise DirectoryPlanRejected(f'unknown excluded node {node_id}')
        window = _window(raw.get('source'), source, f'exclusion {node_id}')
        for identity in [node_id, *_descendants(node_id, parents, nodes, set())]:
            ids.add(identity)
        issues.append({'code': 'outline_directory_excluded',
                       'detail': f'原文排除 {nodes[node_id]["title"]}；依据：{_window_text(source, window)}'})
    return {'ids': ids, 'issues': issues}


def _decisions(nodes, seen, excluded_ids, source_only):
    source_only = set(source_only)
    if source_only & excluded_ids:
        raise DirectoryPlanRejected('a source node is both excluded and source_only')
    if seen & source_only:
        raise DirectoryPlanRejected('a source node is both adopted and source_only')
    missing = [node_id for node_id in nodes if node_id not in seen and node_id not in source_only and node_id not in excluded_ids]
    if missing:
        raise DirectoryPlanRejected(f'source nodes without a decision: {missing}')


def _body(node, source, nodes):
    if node.get('body_windows') is not None:
        points = {(document_id, page, line) for document_id, page, start, end in node['body_windows']
                  for line in range(start, end + 1)}
        lines, copied = [], []
        for document_id, page, line in sorted(points, key=lambda point: source.position(*point)):
            lines.append(source.line(document_id, page, line))
            unit_id = source.unit_at(document_id, page, line)
            copied.append({'document_id': document_id, 'page': page, 'line': line,
                           **({'unit_id': unit_id} if unit_id else {})})
        return '\n'.join(lines), copied
    start = node['content_start'] or node['heading']
    following = [other['content_start'] or other['heading'] for other in nodes.values()
                 if (other['content_start'] or other['heading'])[0] == start[0]
                 and (other['content_start'] or other['heading']) > start]
    end = min(following) if following else None
    lines, copied = [], []
    for page_index, page in enumerate(source.pages(start[0])):
        for line_index, line in enumerate(page.splitlines()):
            point = (start[0], page_index, line_index)
            if point < start or (end is not None and point >= end):
                continue
            unit_id = source.unit_at(start[0], page_index, line_index)
            if not unit_id and (_page_number(line) or _running_header(line, page_index, source.pages(start[0]), node)):
                continue
            lines.append(source.line(start[0], page_index, line_index))
            copied.append({'document_id': start[0], 'page': page_index, 'line': line_index,
                           **({'unit_id': unit_id} if unit_id else {})})
    # Drop blank edges only. A layout indent on the first line is part of that line.
    return '\n'.join(lines).strip('\n'), copied


def _requirement_windows(raw, source):
    first = _window({field: raw.get(field) for field in ('document_id', 'page', 'start_line', 'end_line')},
                    source, 'requirement first span')
    windows = [first]
    continuations = raw.get('continuation_windows', [])
    if not isinstance(continuations, list):
        raise DirectoryPlanRejected('requirement continuation_windows must be source windows')
    previous = first[1], first[3]
    for raw_window in continuations:
        window = _window(raw_window, source, 'requirement continuation')
        if window[0] != first[0] or (window[1], window[2]) <= previous:
            raise DirectoryPlanRejected('requirement continuation must be forward in the same document')
        windows.append(window)
        previous = window[1], window[3]
    return windows


def _requirement_text(source, raw, used):
    document_id, page = raw.get('document_id'), raw.get('page')
    start, end = raw.get('start_line'), raw.get('end_line')
    if not isinstance(start, int) or not isinstance(end, int) or end < start:
        raise DirectoryPlanRejected('requirement window is not continuous')
    lines = []
    for line in range(start, end + 1):
        if (document_id, page, line) in used:
            continue
        lines.append(source.line(document_id, page, line))
    return '\n'.join(lines).strip()


def _parameter_child(parent, source, item, index, *, source_contract=None):
    document_id, page = item.get('document_id'), item.get('page')
    start, end, content = item.get('start_line'), item.get('end_line'), item.get('content_start_line')
    if not all(isinstance(value, int) for value in (start, end, content)) or end < start or not start <= content <= end:
        raise DirectoryPlanRejected('parameter span is not inside its item')
    _window({'document_id': document_id, 'page': page, 'start_line': start, 'end_line': end},
            source, 'parameter first span')
    windows = [(document_id, page, content, end)]
    continuation = item.get('continuation_windows', [])
    if not isinstance(continuation, list):
        raise DirectoryPlanRejected('parameter continuation_windows must be source windows')
    previous = (page, end)
    for raw in continuation:
        window = _window(raw, source, 'parameter continuation')
        if window[0] != document_id or (window[1], window[2]) <= previous:
            raise DirectoryPlanRejected('parameter continuation must be forward in the same document')
        windows.append(window)
        previous = (window[1], window[3])
    selected = {(document_id, page, line) for line in range(start, end + 1)}
    selected.update((identity, number, line) for identity, number, first, last in windows[1:]
                    for line in range(first, last + 1))
    if parent.get('body_windows') is not None:
        visible = {(ref['document_id'], ref['page'], ref['line']) for ref in parent.get('lines', [])}
        if not selected <= visible:
            raise DirectoryPlanRejected('parameter span is outside the explicit parent body')
    title = _business_name(source.line(document_id, page, start))
    copied = [{'document_id': identity, 'page': number, 'line': line}
              for identity, number, first, last in windows for line in range(first, last + 1)]
    if source_contract == PARAMETER_SOURCE_CONTRACT:
        for ref in copied:
            if unit_id := source.unit_at(ref['document_id'], ref['page'], ref['line']):
                ref['unit_id'] = unit_id
    text = '\n'.join(source.line(ref['document_id'], ref['page'], ref['line']) for ref in copied).strip()
    if not title or not text:
        raise DirectoryPlanRejected('parameter item has no source text')
    child = _chapter(f"{parent['id']}:parameter:{index + 1}", title, parent['id'], 'section',
                     (document_id, page, start), None, text, '', None, None, copied)
    child.update(response_kind=parent.get('response_kind', 'form'), subjects=deepcopy(parent.get('subjects', [])),
                 parameter_parent_id=parent['id'], _source_body_rows=_source_rows(source, copied))
    if item.get('title') is not None:
        child['display_title'] = str(item['title']).strip()
    return child


def _parameter_native_lines(source):
    result = {}
    for document in source.documents:
        identity = document['document_id']
        units = set(document['template_parts']) | {grid['unit_id'] for grid in document['grids']}
        for unit_id in units:
            result[identity, unit_id] = set()
        for page, owners in enumerate(document['line_units']):
            for line, unit_id in enumerate(owners):
                if unit_id in units:
                    result[identity, unit_id].add((identity, page, line))
    return result


def _parameter_table_issue(child, reason, *, partial=False):
    return {'code': 'outline_directory_partial_table' if partial else 'outline_directory_table_unbound',
            'detail': f'“{child.get("display_title", child["title"])}”的原表关联尚未确认：{reason}；'
                      '原文已保留，请对照父章原表核定后在Word中安排引用。'}


def _prepare_parameter_tables(child, source, item, native_lines):
    touched = list(dict.fromkeys((ref['document_id'], ref.get('unit_id')) for ref in child['lines']
                                if (ref['document_id'], ref.get('unit_id')) in native_lines))
    if not touched or child.get('response_kind') != 'narrative':
        return
    selected = {(item['document_id'], item['page'], line) for line in range(item['start_line'], item['end_line'] + 1)}
    selected.update((raw['document_id'], raw['page'], line) for raw in item.get('continuation_windows', [])
                    for line in range(raw['start_line'], raw['end_line'] + 1))
    candidates = []
    for document_id, unit_id in touched:
        owned = native_lines[document_id, unit_id]
        part = source.template_part(document_id, unit_id)
        if not owned or part is None or part.get('selectors'):
            child['_parameter_table_issue'] = _parameter_table_issue(child, '缺少可核验的完整来源原表')
            return
        if not owned <= selected:
            child['_parameter_table_issue'] = _parameter_table_issue(child, '本条只选择了部分原表', partial=True)
            return
        for page in {point[1] for point in owned}:
            lines = [point[2] for point in owned if point[1] == page]
            if any(source.line(document_id, page, line).strip() and source.unit_at(document_id, page, line) != unit_id
                   for line in range(min(lines), max(lines) + 1)):
                child['_parameter_table_issue'] = _parameter_table_issue(child, f'来源第{page + 1}页表内仍有未确认的行')
                return
        candidates.append({'document_id': document_id, 'unit_id': unit_id, 'part': deepcopy(part)})
    child['_parameter_native_parts'] = candidates
    child['_parameter_text_lines'] = [source.line(ref['document_id'], ref['page'], ref['line']) for ref in child['lines']]


def _parameter_part_key(part):
    return json.dumps({'source_ref': part['source_ref'], 'selectors': part.get('selectors', [])},
                      sort_keys=True, ensure_ascii=False)


def _bind_parameter_tables(compiled, nodes):
    issues = []
    for child in compiled['chapters']:
        if child.get('_parameter_table_issue'):
            issues.append(child['_parameter_table_issue'])
            continue
        parts = child.get('_parameter_native_parts')
        if not parts:
            continue
        parent_id = child.get('parameter_parent_id')
        parent, node = nodes.get(parent_id), nodes.get(child['id'])
        if parent_id != child.get('parent_id') or parent is None or node is None:
            issues.append(_parameter_table_issue(child, '未能定位同一父章的原表'))
            continue
        targets = [target for target in node['targets'] if target['purpose'] == child['text']]
        links = []
        for target in targets:
            related = []
            for candidate in parts:
                key = _parameter_part_key(candidate['part'])
                matches = [original for original in parent['targets']
                           if original.get('subject') == target.get('subject')
                           for part in original.get('template_refs', []) if _parameter_part_key(part) == key]
                if len(matches) != 1:
                    break
                related.append(matches[0]['target_id'])
            if len(related) != len(parts):
                break
            links.append((target, related))
        if not targets or len(links) != len(targets):
            issues.append(_parameter_table_issue(child, '父原表的来源版本、选择或主体不唯一匹配'))
            continue
        linked = {(candidate['document_id'], candidate['unit_id']) for candidate in parts}
        prose = '\n'.join(text for ref, text in zip(child['lines'], child['_parameter_text_lines'])
                          if (ref['document_id'], ref.get('unit_id')) not in linked).strip()
        rows = deepcopy(child.get('_source_body_rows', []))
        for row in rows:
            if (row['document_id'], row.get('unit_id')) in linked:
                row.update(render_start=0, render_end=len(row['text']), rendered=False)
        for target, related in links:
            target['purpose'] = prose or '原表见关联响应位置。'
            target['_source_rows'] = deepcopy(rows)
            if not prose:
                target['_source_generated'] = True
            target['related_target_ids'] = list(dict.fromkeys([*target.get('related_target_ids', []), *related]))
    return issues


def _obligations(item, entry, source, covered=(), *, source_lines=None, source_rows=None):
    texts, used = [], set(covered)
    for window in item.get('clause') or []:
        document_id, page, start, end = _window(window, source, 'clause')
        text = _requirement_text(source, window, used)
        texts.append(text)
        if text and (source_lines is not None or source_rows is not None):
            refs = [_point_dict((document_id, page, line)) for line in range(start, end + 1)
                    if (document_id, page, line) not in used]
            if source_lines is not None:
                source_lines.extend(refs)
            if source_rows is not None:
                source_rows.extend(_source_rows(source, refs, trim=True))
        used.update((document_id, page, line) for line in range(start, end + 1))
    if entry is not None and entry['name'] not in used:
        texts.append(source.line(*entry['name']))
        if source_lines is not None and texts[-1].strip():
            source_lines.append(_point_dict(entry['name']))
        if source_rows is not None and texts[-1].strip():
            source_rows.extend(_source_rows(source, [_point_dict(entry['name'])]))
    return '\n'.join(text for text in texts if text.strip())


def _condition(item, source):
    window = item.get('condition')
    if window is None:
        return None
    return _window_text(source, _window(window, source, 'condition'))


def _children(node_id, parents, nodes, excluded_ids):
    children = [candidate for candidate, parent in parents.items() if parent == node_id and candidate not in excluded_ids]
    return sorted(children, key=lambda candidate: nodes[candidate]['heading'])


def _descendants(node_id, parents, nodes, excluded_ids):
    result = []
    for child in _children(node_id, parents, nodes, set()):
        if child in excluded_ids:
            continue
        result.append(child)
        result.extend(_descendants(child, parents, nodes, excluded_ids))
    return result


def _scope_title(scope, source):
    title = scope.get('title')
    if title is None:
        return None
    point = _point(title, source, 'scope title')
    return _business_name(source.line(*point))


def _running_header(line, page_index, pages, node):
    text = line.strip()
    if not text or text == node['title']:
        return False
    openings = [next((item.strip() for item in page.splitlines() if item.strip()), '') for page in pages]
    return openings.count(text) > 1 and text == openings[page_index]


def _page_number(line):
    return line.strip().isdigit()


def _number_only(title):
    compact = _compact(title)
    for token in ('附件', '附录', '附表'):
        compact = compact.replace(token, '')
    return not compact or compact.isdigit()


def _continued_heading(source, point, count=None):
    """Join a heading broken by the layout while a parenthesis is open, or over its selected lines."""
    document_id, page, line = point
    lines = source.pages(document_id)[page].splitlines()
    if count is not None:
        if type(count) is not int or not 1 <= count <= 4 or line + count > len(lines):
            raise DirectoryPlanRejected('heading_lines must select consecutive lines on the heading page')
        return ''.join(part.strip() for part in lines[line:line + count])
    parts = [lines[line]]
    while _unclosed(''.join(parts)) and line + len(parts) < len(lines):
        nxt = lines[line + len(parts)]
        if _ENUM.match(nxt.strip()):
            break
        parts.append(nxt)
    return ''.join(part.strip() for part in parts)


def _unclosed(text):
    return text.count('（') + text.count('(') > text.count('）') + text.count(')')


def _business_name(line):
    name = _SPACE.sub(' ', _CJK_GAP.sub('', _ENUM.sub('', line.strip(), count=1))).strip()
    return name.rstrip('；;')


def _parent_heading(chapter, chapters):
    if chapter.get('parent_id') is None:
        return None
    for candidate in chapters.values():
        if candidate['id'] == chapter['parent_id']:
            return _heading(candidate)
    return 'unadopted_parent', chapter['parent_id']


def _effective_group(chapter, identities, key='group'):
    seen = set()
    while chapter and chapter['id'] not in seen:
        seen.add(chapter['id'])
        if chapter.get('group') is not None:
            return chapter.get(key)
        chapter = identities.get(chapter.get('parent_id'))
    return None


def _heading(chapter):
    heading = chapter['heading']
    return heading['document_id'], heading['page'], heading['line']


def _conflict_detail(left, right, by_a, by_b, differences):
    labels = {'title': '标题', 'parent_id': '父级', 'presentation': '呈现方式', 'group': '分组', 'group_heading': '分组来源',
              'response_kind': '响应类型', 'subjects': '响应主体', 'body': '正文范围',
              'condition': '适用条件', 'obligations': '补充义务', 'obligation_lines': '补充义务来源'}

    def display(value):
        if value is None or value == '':
            return '未选择'
        return value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)

    values = []
    for field, (first, second) in differences.items():
        if field == 'parent_id':
            first = f'{_parent_title(left, by_a)} {display(first)}'
            second = f'{_parent_title(right, by_b)} {display(second)}'
        values.append(f'{labels[field]} [{field}]：首份“{display(first)}”；另一份“{display(second)}”')
    return (f'两份计划对“{left["title"]}”的{"、".join(labels[field] for field in differences)}不一致，'
            f'保留先完成的一份；差异待核；' + '；'.join(values))


def _parent_title(chapter, chapters):
    for candidate in chapters.values():
        if candidate['id'] == chapter.get('parent_id'):
            return candidate['title']
    return f'未采用父节点 {chapter["parent_id"]}' if chapter.get('parent_id') else '无'


def _root(node_id, parents):
    seen = set()
    current = node_id
    while parents.get(current):
        if current in seen:
            raise DirectoryPlanRejected(f'source node {node_id} has a parent cycle')
        seen.add(current)
        current = parents[current]
    return current


def _creates_cycle(node_id, parent_id, parents):
    current = parent_id
    seen = {node_id}
    while current:
        if current in seen:
            return True
        seen.add(current)
        current = parents.get(current)
    return False


def _heading_key(heading):
    heading = heading or {}
    return heading.get('document_id') or '', heading.get('page') or 0, heading.get('line') or 0


def _empty(detail):
    return {'chapters': [], 'issues': [{'code': 'outline_directory_rejected', 'detail': detail}]}


def _group_identity(chapter):
    heading = chapter.get('group_heading')
    value = heading if heading is not None else {
        'document_id': chapter['heading']['document_id'], 'source_name': chapter.get('group')}
    return 'group-title-' + hashlib.sha256(
        json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(',', ':')).encode()
    ).hexdigest()


def _nest(chapters, *, source_nodes=None):
    group_identity = _group_identity
    parameter_parents = {chapter['parameter_parent_id'] for chapter in chapters
                         if chapter.get('parameter_parent_id')
                         and chapter['parameter_parent_id'] == chapter.get('parent_id')}
    nodes = {chapter['id']: _outline_chapter(chapter, parameter_parent=chapter['id'] in parameter_parents)
             for chapter in chapters}
    containers = {}
    for chapter in chapters:
        if (chapter.get('group') and chapter.get('group_heading') == chapter['heading']
                and chapter.get('parent_id') not in nodes
                and chapter.get('presentation') not in (DirectoryPresentation.CONTENT, DirectoryPresentation.COVER)):
            containers.setdefault(group_identity(chapter), []).append(chapter['id'])
    containers = {identity: values[0] for identity, values in containers.items() if len(values) == 1}
    roots, volumes, placed = [], {}, set()
    for chapter in chapters:
        parent = chapter['parent_id']
        node = nodes[chapter['id']]
        if parent and parent in nodes and parent != chapter['id']:
            nodes[parent]['children'].append(node)
            continue
        group = (chapter.get('group') or '').strip()
        identity = group_identity(chapter) if group else None
        if identity in containers:
            volume = nodes[containers[identity]]
            volume['is_volume'] = True
            if identity not in placed:
                roots.append(volume)
                placed.add(identity)
            if chapter['id'] != containers[identity]:
                volume['children'].append(node)
        elif group and (group != chapter['title'] or chapter.get('group_heading') not in (None, chapter['heading'])):
            identity = group_identity(chapter)
            volume = volumes.get(identity)
            if volume is None:
                volume = {'chapter_id': f'volume-{len(volumes) + 1}', 'title': chapter.get('group_display_title') or group, 'targets': [],
                          'children': [], 'is_volume': True, 'presentation_role': 'body', '_pending': []}
                volumes[identity] = volume
                roots.append(volume)
            volume['_pending'].append(chapter)
        else:
            roots.append(node)
    for volume in volumes.values():
        pending = volume.pop('_pending')
        if not any(item.get('entry') is not None for item in pending):
            pending.sort(key=lambda item: _heading_key(item.get('heading')))
        volume['children'] = [nodes[item['id']] for item in pending]
    restored = {}
    for chapter in chapters:
        if chapter.get('group_basis_windows'):
            identity = group_identity(chapter)
            volume = nodes.get(containers.get(identity)) or volumes.get(identity)
            if volume is not None:
                restored[id(volume)] = _heading_key(chapter['group_heading'])
    start = 0
    while start < len(roots):
        order = restored.get(id(roots[start]))
        if order is None:
            start += 1
            continue
        end = start + 1
        while end < len(roots) and (following := restored.get(id(roots[end]))) is not None and following[0] == order[0]:
            end += 1
        roots[start:end] = sorted(roots[start:end], key=lambda volume: restored[id(volume)][1:])
        start = end
    for chapter in chapters:
        node = nodes[chapter['id']]
        if not node['targets'] and not node['children']:
            subjects = chapter.get('subjects') or [None]
            node['targets'] = [{**_verbatim_target('narrative', chapter['title']),
                                '_source_generated': True,
                                **({'subject': subject['role']} if subject else {})} for subject in subjects]
    if source_nodes is not None:
        source_nodes.update(nodes)
    return roots


def _assign_ids(chapters):
    def walk(entries, parent=()):
        for ordinal, chapter in enumerate(entries, 1):
            path = (*parent, str(ordinal))
            chapter['chapter_id'] = 'chapter-' + '.'.join(path)
            for index, target in enumerate(chapter['targets'], 1):
                target['target_id'] = f"{chapter['chapter_id']}:target-{index}"
            walk(chapter['children'], path)
    walk(chapters)
    return chapters


def _outline_chapter(chapter, *, parameter_parent=False):
    targets = []
    def source_target(kind, text, rows=None, *, generated=False):
        target = _verbatim_target(kind, text)
        if rows is not None:
            target['_source_rows'] = deepcopy(rows)
        if generated:
            target['_source_generated'] = True
        return target
    kind = chapter.get('response_kind', 'form')
    original_kind = 'form' if parameter_parent and kind == 'narrative' else kind
    body, obligations = chapter['text'].strip(), chapter['obligations'].strip()
    if chapter.get('template_segments'):
        for segment in chapter['template_segments']:
            target = source_target(original_kind, segment.get('text') or chapter['title'], segment.get('_source_rows'),
                                   generated=not segment.get('text'))
            if segment.get('part'):
                target['template_refs'] = [_public_part(segment['part'])]
            targets.append(target)
    elif body or chapter.get('template_parts'):
        target = source_target(original_kind, body or chapter['title'], chapter.get('_source_body_rows'),
                               generated=not body)
        if chapter.get('template_parts'):
            target['template_refs'] = [_public_part(part) for part in chapter['template_parts']]
        targets.append(target)
    if original_kind != kind:
        targets.append(source_target('narrative', f"{chapter['title']}（本章整体响应）", generated=True))
    common = []
    if obligations and obligations != body:
        common.append(source_target('narrative', obligations, chapter.get('_source_obligation_rows')))
    for index, requirement in enumerate(chapter.get('requirements', [])):
        rows = chapter.get('_requirement_rows', [])
        requirement_target = source_target('narrative', requirement, rows[index] if index < len(rows) else None)
        requirement_target['enterprise_response'] = True
        common.append(requirement_target)
    materials = []
    for index, material in enumerate(chapter.get('materials', [])):
        rows = chapter.get('_material_rows', [])
        materials.append(source_target(kind, material, rows[index] if index < len(rows) else None))
    for segment in chapter.get('material_segments', []):
        target = source_target(kind, segment.get('text') or chapter['title'], segment.get('_source_rows'),
                               generated=not segment.get('text'))
        if segment.get('part'):
            target['template_refs'] = [_public_part(segment['part'])]
        materials.append(target)
    if chapter.get('subjects'):
        targets = [{**deepcopy(target), 'subject': subject['role']}
                   for subject in chapter['subjects'] for target in [*targets, *materials]] + common
    else:
        targets = [*targets, *common, *materials]
    condition = (chapter.get('condition') or '').strip()
    held = '\n'.join(target['purpose'] for target in targets)
    if condition and condition not in held.splitlines():
        targets.append(source_target('narrative', condition, chapter.get('_source_condition_rows')))
    role = chapter['presentation'] if chapter.get('presentation') in (
        DirectoryPresentation.CONTENT, DirectoryPresentation.COVER) else 'body'
    return {'chapter_id': chapter['id'], 'title': chapter.get('display_title') or chapter['title'], 'targets': targets, 'children': [],
            'is_volume': False, 'presentation_role': role}


def _verbatim_target(kind, purpose):
    return {'target_id': 'pending', 'kind': kind, 'purpose': purpose, 'rule_refs': [], 'source_refs': [],
            'manual_fill': True, 'support_origins': ['tender']}
