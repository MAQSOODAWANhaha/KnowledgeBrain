"""Resolve directory source coordinates and attach original template content."""
from copy import deepcopy
import json

from docreader.tender.status import DocumentRole


class DirectoryPlanRejected(ValueError):
    def __init__(self, detail):
        super().__init__(detail)
        self.detail = detail


_ROLES = frozenset(DocumentRole)


_POINT = frozenset(('document_id', 'page', 'line'))


_WINDOW = frozenset(('document_id', 'page', 'start_line', 'end_line'))


_BINDING = frozenset(('id', 'source', 'response_node_id', 'reference_node_ids'))


class _Source:
    def __init__(self, documents):
        if not isinstance(documents, list) or not documents:
            raise DirectoryPlanRejected('directory source requires the registered documents')
        self.documents, self.by_id = [], {}
        for index, document in enumerate(documents):
            _keys(document, frozenset(('document_id', 'role', 'pages', 'line_units', 'template_parts',
                                       'ocr_issues', 'source_review_issues', 'unread_pages', 'grids',
                                       'continuations', 'layout_decoration', 'body_projection')), 'source document')
            identity, role, pages = document.get('document_id'), document.get('role'), document.get('pages')
            if not isinstance(identity, str) or not identity or identity in self.by_id:
                raise DirectoryPlanRejected(f'duplicate or empty document {identity}')
            if role not in _ROLES:
                raise DirectoryPlanRejected(f'document {identity} has an unknown role')
            if not isinstance(pages, list) or not all(isinstance(page, str) for page in pages):
                raise DirectoryPlanRejected(f'document {identity} has no source pages')
            record = {'document_id': identity, 'role': role, 'pages': pages, 'index': index,
                      'line_units': document.get('line_units') or [],
                      'template_parts': document.get('template_parts') or {},
                      'grids': document.get('grids') or [],
                      'ocr_issues': document.get('ocr_issues') or [],
                      'source_review_issues': document.get('source_review_issues') or [],
                      'continuations': list(document.get('continuations') or []),
                      'layout_decoration': document.get('layout_decoration') or [],
                      'body_projection': list(document.get('body_projection') or [])}
            self.documents.append(record)
            self.by_id[identity] = record

    def line(self, document_id, page, line):
        document = self._document(document_id)
        if page < 0 or page >= len(document['pages']):
            raise DirectoryPlanRejected('source line is outside the document')
        lines = document['pages'][page].splitlines()
        if line < 0 or line >= len(lines):
            raise DirectoryPlanRejected('source line is outside the document')
        shown = lines[line]
        for item in document.get('body_projection') or []:
            if item.get('page') == page and item.get('line') == line and isinstance(item.get('text'), str):
                shown = item['text']
        return shown

    def pages(self, document_id):
        return self._document(document_id)['pages']

    def unit_at(self, document_id, page, line):
        owners = self._document(document_id).get('line_units') or []
        if page < 0 or page >= len(owners) or line < 0 or line >= len(owners[page]):
            return None
        return owners[page][line]

    def template_part(self, document_id, unit_id):
        return (self._document(document_id).get('template_parts') or {}).get(unit_id)

    def position(self, document_id, page, line):
        return self._document(document_id)['index'], page, line

    def _document(self, document_id):
        try:
            return self.by_id[document_id]
        except KeyError:
            raise DirectoryPlanRejected(f'unknown document {document_id}') from None


def _apply_format_bindings(plan, source, chapters):
    """Link an appendix or alias only where the plan cites the source line and the node ids."""
    known = {chapter['id']: chapter for chapter in chapters}
    issues, seen = [], set()
    for raw in plan.get('format_bindings') or []:
        _keys(raw, _BINDING, 'format binding')
        identity = raw.get('id')
        if not isinstance(identity, str) or not identity or identity in seen:
            issues.append({'code': 'outline_directory_binding_rejected', 'detail': '对应关系编号缺失或重复，未采用'})
            continue
        seen.add(identity)
        try:
            window = _window(raw.get('source'), source, f'format binding {identity}')
        except DirectoryPlanRejected as error:
            issues.append({'code': 'outline_directory_binding_rejected', 'detail': error.detail})
            continue
        response = raw.get('response_node_id')
        references = raw.get('reference_node_ids') or []
        if response not in known or not isinstance(references, list) or response in references or any(
                not isinstance(item, str) or item not in known for item in references):
            issues.append({'code': 'outline_directory_binding_rejected',
                           'detail': f'对应关系“{identity}”没有落到已采用的章节，未采用'})
            continue
        basis = _window_text(source, window)
        known[response].setdefault('format_bindings', []).append(
            {'id': identity, 'source': basis, 'reference_ids': list(references)})
        referred = '、'.join(known[item]['title'] for item in references)
        suffix = f'；引用章节：{referred}' if referred else ''
        issues.append({'code': 'outline_directory_binding',
                       'detail': f'「{known[response]["title"]}」对应原文「{basis}」{suffix}'})
    return issues


def _source_rows(source, refs, *, trim=False):
    rows = [{**deepcopy(ref), 'text': source.line(ref['document_id'], ref['page'], ref['line'])} for ref in refs]
    if trim:
        text = '\n'.join(row['text'] for row in rows)
        first, last, offset = len(text) - len(text.lstrip()), len(text.rstrip()), 0
        for row in rows:
            size = len(row['text'])
            start = min(size, max(0, first - offset))
            end = max(start, min(size, last - offset))
            row.update(render_start=start, render_end=end,
                       rendered=offset + size >= first and offset < last)
            offset += size + 1
    return rows


def _place_continuation_grids(chapters, source):
    """Keep both grids of a link in the chapter that already holds one of them.

    A grid that already belongs to another chapter stays there. Unselected
    prose is not copied into the chapter body.
    """
    def holders(document_id, unit_id):
        found = []
        for chapter in chapters:
            for part in chapter.get('template_parts') or []:
                ref = part.get('source_ref') or {}
                if ref.get('unit_id') != unit_id:
                    continue
                owner = part.get('_document_id')
                if owner not in (None, document_id):
                    continue
                if chapter not in found:
                    found.append(chapter)
        return found

    for document in source.documents:
        for link in document.get('continuations') or []:
            if link.get('kind') != 'ruled_table':
                continue
            before_id, after_id = link.get('before_table_id'), link.get('after_table_id')
            before_holders, after_holders = holders(document['document_id'], before_id), holders(document['document_id'], after_id)
            if len(before_holders) == 1 and not after_holders:
                _append_continuation_part(before_holders[0], source, document['document_id'], after_id, link, later=True)
            elif len(after_holders) == 1 and not before_holders:
                _append_continuation_part(after_holders[0], source, document['document_id'], before_id, link, later=False)
                if link.get('repeated_header_rows'):
                    _mark_later_header(after_holders[0], document['document_id'], after_id, link['repeated_header_rows'])
            elif len(before_holders) == 1 and before_holders == after_holders and link.get('repeated_header_rows'):
                _mark_later_header(before_holders[0], document['document_id'], after_id, link['repeated_header_rows'])
    for chapter in chapters:
        parts = chapter.get('template_parts') or []
        parts.sort(key=lambda part: _continuation_page(source, part))


def _continuation_page(source, part):
    if isinstance(part.get('_source_page'), int):
        document_id = part.get('_document_id')
        for document in source.documents:
            if document_id in (None, document['document_id']):
                return document['index'], part['_source_page']
        return 0, part['_source_page']
    unit_id = (part.get('source_ref') or {}).get('unit_id')
    owner = part.get('_document_id')
    for document in source.documents:
        if owner not in (None, document['document_id']):
            continue
        for page, rows in enumerate(document.get('line_units') or []):
            if unit_id in (rows or []):
                return document['index'], page
    return 0, 0


def _append_continuation_part(chapter, source, document_id, unit_id, link, *, later):
    part = source.template_part(document_id, unit_id)
    if part is None:
        return
    added = deepcopy(part)
    added['_document_id'] = document_id
    added['_source_page'] = link.get('after_page') if later else link.get('before_page')
    if later and link.get('repeated_header_rows') and added.get('header_row_count') is None:
        added['header_row_count'] = link['repeated_header_rows']
    chapter.setdefault('template_parts', []).append(added)


def _mark_later_header(chapter, document_id, unit_id, count):
    for part in chapter.get('template_parts') or []:
        ref = part.get('source_ref') or {}
        if ref.get('unit_id') != unit_id or part.get('_document_id') not in (None, document_id):
            continue
        if part.get('_document_id') != document_id:
            continue
        if part.get('header_row_count') is None:
            part['header_row_count'] = count


def _attach_template_parts(chapters, source, issues=None):
    for chapter in chapters:
        parts, seen = [], set()
        for line in chapter.get('lines', []):
            unit_id = line.get('unit_id')
            identity = line['document_id'], unit_id
            if not unit_id or identity in seen:
                continue
            seen.add(identity)
            if not _covers_grid(chapter, source, line['document_id'], unit_id):
                if chapter.get('body_windows') is not None and issues is not None:
                    issues.append({'code': 'outline_directory_partial_table',
                                   'detail': f'{line["document_id"]}第{line["page"] + 1}页表{unit_id}未完整覆盖，保留已选原文，原表待核'})
                continue
            part = source.template_part(line['document_id'], unit_id)
            if part is None:
                continue
            part = deepcopy(part)
            part['_document_id'] = line['document_id']
            part['_source_page'] = line['page']
            parts.append(part)
        if parts:
            chapter['template_parts'] = parts


def _segment_template_content(chapters, source):
    """Keep prose and fully located tables in source order."""
    for chapter in chapters:
        parts = chapter.get('template_parts') or []
        refs = chapter.get('lines') or []
        if not parts or not refs:
            continue
        positions = {}
        for index, ref in enumerate(refs):
            part = source.template_part(ref['document_id'], ref.get('unit_id'))
            if part is not None:
                positions.setdefault(_template_identity(part), []).append(index)
        spans = {}
        for part in parts:
            identity = _template_identity(part)
            indices = positions.get(identity) or []
            if not indices:
                continue
            start, end = indices[0], indices[-1]
            # An unrelated substantive line inside the span cannot be discarded.
            if any(_part_foreign(source, refs[index], part)
                   and source.line(refs[index]['document_id'], refs[index]['page'], refs[index]['line']).strip()
                   for index in range(start, end + 1)):
                continue
            spans[start] = (end, part)
        if not spans:
            continue
        segments, text, prose_refs, used = [], [], [], set()
        def flush():
            content = '\n'.join(text).strip()
            if content:
                segments.append({'text': content, '_source_rows': _source_rows(source, prose_refs)})
            text.clear()
            prose_refs.clear()
        index = 0
        while index < len(refs):
            if index in spans:
                flush()
                end, part = spans[index]
                segments.append({'part': part})
                used.add(_template_identity(part))
                index = end + 1
                continue
            ref = refs[index]
            text.append(source.line(ref['document_id'], ref['page'], ref['line']))
            prose_refs.append(ref)
            index += 1
        flush()
        unused = [part for part in parts if _template_identity(part) not in used]
        for part in sorted(unused, key=lambda item: item.get('_source_page') if isinstance(item.get('_source_page'), int) else 10**9):
            page = part.get('_source_page') if isinstance(part.get('_source_page'), int) else 10**9
            inserted = False
            for index, segment in enumerate(segments):
                if _segment_page(segment) > page:
                    segments.insert(index, {'part': part})
                    inserted = True
                    break
            if not inserted:
                segments.append({'part': part})
        chapter['template_segments'] = segments


def _part_foreign(source, ref, part):
    owner = source.template_part(ref['document_id'], ref.get('unit_id'))
    if owner is None:
        return True
    return _template_identity(owner) != _template_identity(part)


def _segment_page(segment):
    if 'part' in segment and isinstance(segment['part'].get('_source_page'), int):
        return segment['part']['_source_page']
    rows = segment.get('_source_rows') or []
    pages = [row.get('page') for row in rows if isinstance(row.get('page'), int)]
    return min(pages) if pages else 0


def _template_identity(part):
    return json.dumps(part['source_ref'], sort_keys=True, ensure_ascii=False)


def _public_part(part):
    return {key: value for key, value in part.items() if not str(key).startswith('_')}


def _place_wrapped_grids(chapters, source, issues=None):
    """A native grid still belongs to a chapter when a wrapped cell is not one layout line."""
    claimed = {_template_identity(part) for chapter in chapters for part in chapter.get('template_parts') or []}
    for document in source.documents:
        for grid in document.get('grids') or []:
            part = source.template_part(document['document_id'], grid['unit_id'])
            if part is None or _template_identity(part) in claimed:
                continue
            # A table located by PDF coordinates cannot belong to a chapter
            # whose source range does not include those lines.
            page = grid.get('page')
            owners = document.get('line_units') or []
            if isinstance(page, int) and 0 <= page < len(owners) and grid['unit_id'] in owners[page]:
                continue
            ranked = []
            cells = [cell for row in grid.get('rows') or [] for cell in row]
            if len(cells) < 2:
                continue
            for chapter in chapters:
                owned = [line for line in chapter.get('lines') or []
                         if line.get('document_id') == document['document_id'] and line.get('page') == grid.get('page')]
                if not owned:
                    continue
                if chapter.get('body_windows') is not None:
                    if issues is not None:
                        issues.append({'code': 'outline_directory_table_unbound',
                                       'detail': f'{document["document_id"]}第{page + 1}页表{grid["unit_id"]}未能完整定位到显式正文，保留原文待核'})
                    continue
                text = _compact(chapter.get('text') or '')
                hits = sum(1 for cell in cells if _cell_found(cell, text, chapter.get('text') or ''))
                ratio = hits / len(cells)
                # Wrapped headers often miss half the cells. The grid still belongs to the chapter that holds the page.
                if (hits >= 2 and ratio >= 0.5) or (len(owned) >= 3 and hits >= 1):
                    ranked.append((ratio, len(owned), -len(chapter.get('lines') or []), chapter))
            if not ranked:
                continue
            ranked.sort(key=lambda item: (item[0], item[1], item[2]), reverse=True)
            chapter = ranked[0][-1]
            chapter.setdefault('template_parts', []).append(part)
            claimed.add(_template_identity(part))


def _cell_found(cell, compact_text, raw_text):
    target = _compact(cell)
    if len(target) < 2:
        return False
    if target in compact_text:
        return True
    if len(target) < 4:
        return False
    cursor = 0
    for line in str(raw_text).splitlines():
        piece = _compact(line)
        if len(piece) < 2 or not target.startswith(piece, cursor):
            continue
        cursor += len(piece)
        if cursor == len(target):
            return True
    return False


def _covers_grid(chapter, source, document_id, unit_id):
    present = {(line['page'], line['line']) for line in chapter.get('lines', [])
               if line.get('document_id') == document_id and line.get('unit_id') == unit_id}
    owners = source._document(document_id).get('line_units') or []
    needed = {(page, line) for page, rows in enumerate(owners) for line, owner in enumerate(rows) if owner == unit_id}
    return bool(needed) and needed <= present


def _point(value, source, label):
    if not isinstance(value, dict):
        raise DirectoryPlanRejected(f'{label} must be a source line')
    _keys(value, _POINT, label)
    document_id, page, line = value.get('document_id'), value.get('page'), value.get('line')
    if not isinstance(document_id, str) or not isinstance(page, int) or not isinstance(line, int):
        raise DirectoryPlanRejected(f'{label} must be a source line')
    source.line(document_id, page, line)
    return document_id, page, line


def _window(value, source, label) -> tuple[str, int, int, int]:
    if not isinstance(value, dict):
        raise DirectoryPlanRejected(f'{label} must be a continuous source window')
    _keys(value, _WINDOW, label)
    document_id = value.get('document_id')
    page = value.get('page')
    start = value.get('start_line')
    end = value.get('end_line')
    if (not isinstance(document_id, str) or not isinstance(page, int) or not isinstance(start, int)
            or not isinstance(end, int) or end < start):
        raise DirectoryPlanRejected(f'{label} must be a continuous source window')
    source.line(document_id, page, start)
    source.line(document_id, page, end)
    return document_id, page, start, end


def _window_text(source, window):
    document_id, page, start, end = window
    return '\n'.join(source.pages(document_id)[page].splitlines()[start:end + 1])


def _keys(value, allowed, label):
    if not isinstance(value, dict):
        raise DirectoryPlanRejected(f'{label} must be an object')
    unknown = set(value) - allowed
    if unknown:
        raise DirectoryPlanRejected(f'{label} contains {"、".join(sorted(unknown))}')


def _point_dict(point):
    if point is None:
        return None
    if isinstance(point, dict):
        return point
    return {'document_id': point[0], 'page': point[1], 'line': point[2]}


def _compact(text):
    return ''.join(str(text).split())
