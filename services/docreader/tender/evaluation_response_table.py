"""Bind a form's explicit instruction to the printed evaluation criteria in its frozen source."""

from collections import defaultdict
import re

from docreader.tender.authoring_excerpts import response_row_id
from docreader.tender.bid_format_outline import _page_edges
from docreader.tender.directory_compile import _chapter_boundary, _format_heading
from docreader.tender.evidence.references import EvidenceRepository, fragment, selector


_MANDATE = re.compile(r'(?:投标人|供应商)(?:应当|必须|应|须|需)对(?:招标文件)?(第[一二三四五六七八九十百0-9]+章)'
                      r'评标(?:办法|方法)[^。；;]{0,50}逐条(?:响应|应答)')
_FORM_COLUMNS = ({'序号'}, {'评价条款', '评审条款'}, {'投标响应情况', '响应情况'},
                 {'证明资料所在文件及页码', '证明材料所在文件及页码'})
_SOURCE_HEADERS = ({'序号', '评审因素', '评审标准', '评审依据'},
                   {'序号', '评审因素', '分值', '评审标准', '评审依据'})
_PRICE = re.compile(r'(?:\d+(?:[.．]\d+)*[.．、]?)?(?:报价|价格)(?:评审|评分)(?:办法|标准)?$')
_GROUP = re.compile(r'(?:\d+(?:[.．]\d+)*[.．、]?)?(?:初步评审|详细评审|商务评审|技术评审)(?:[（(][^）)]{1,18}[）)])?$')


def _compact(text):
    return ''.join(text.split())


def _headers(grid):
    return {c['column']: _compact(c['text']) for c in grid['cells'] if c['row'] == 0}


def _review_header(grid):
    names = _headers(grid)
    return (len(set(names.values())) == grid['column_count'] and set(names.values()) in _SOURCE_HEADERS
            and all(c['row_span'] == c['col_span'] == 1 for c in grid['cells'] if c['row'] == 0))


def _layout(part, grid):
    headers = _headers(grid)
    if grid['column_count'] != 4 or len(headers) != 4:
        return None
    columns = [next((col for col, value in headers.items() if value in names), None) for names in _FORM_COLUMNS]
    if None in columns:
        return None
    cells = {(c['row'], c['column']): c for c in grid['cells']}
    end = 0
    for row in range(1, grid['row_count']):
        if cells.get((row, columns[0]), {}).get('text', '').strip() != str(row):
            break
        if any((row, col) not in cells or cells[row, col]['row_span'] != 1 or cells[row, col]['col_span'] != 1
               or (col != columns[0] and cells[row, col]['text'].strip()) for col in columns):
            return None
        end = row
    if not end:
        return None
    return {'source_ref': part['source_ref'], 'repeat_start_row': 1, 'repeat_end_row': end,
            **dict(zip(('sequence_column', 'source_column', 'response_column', 'proof_column'), columns))}


def _events(document, chapter):
    title = re.compile(re.escape(chapter) + r'评标(?:办法|方法)(?:[（(][^()（）]{1,25}[）)])?$')
    lines = [(page, line, text.strip()) for page, body in enumerate(document['pages'])
             for line, text in enumerate(body.splitlines()) if text.strip()]
    begins = [i for i, (_, _, text) in enumerate(lines) if title.fullmatch(_compact(text))]
    if len(begins) != 1:
        return None
    start, = begins
    stop = next((i for i in range(start + 1, len(lines)) if _chapter_boundary(lines[i][2])
                 or _format_heading(lines[i][2])), len(lines))
    edges = _page_edges([document])
    records, seen = [], set()
    owners = document.get('line_units') or []
    for page, line, text in lines[start + 1:stop]:
        if (document['document_id'], page, line) in edges:
            continue
        unit = owners[page][line] if page < len(owners) and line < len(owners[page]) else None
        if unit in document.get('template_parts', {}):
            if unit in seen:
                continue
            seen.add(unit)
        else:
            unit = None
        records.append((page, text, unit))
    return records


def _same_columns(first, second):
    a, b = first['grid'].get('widths_mm'), second['grid'].get('widths_mm')
    if not a or not b or len(a) != len(b):
        return False
    left, right = first['locator'], second['locator']
    return (all(abs(x - y) <= 1.0 for x, y in zip(a, b))
            and all(k in left and k in right and abs(left[k] - right[k]) <= 3.5 for k in ('left', 'right')))


def _excerpt(ref, entry):
    return {'source_ref': ref, 'selectors': [selector(entry)]}


def _printed_ref(index_ref, matches):
    candidates = [r for r in matches if r.get('text_basis') == 'pdf_literal'] or matches
    if len(candidates) != 1:
        return None
    entry, = candidates
    return _excerpt({'source_index_ref': index_ref, 'unit_id': entry['unit_id']}, entry)


def _table_group(events, start, units, ranges, index_ref, pages_to_check):
    """Keep each numbered row once. Prove any split at the native column and page boundary."""
    page, _, first = events[start]
    header = _headers(units[first]['grid'])
    sequence = next(c for c, name in header.items() if name == '序号')
    factor = next(c for c, name in header.items() if name == '评审因素')
    standard = next(c for c, name in header.items() if name == '评审标准')
    rows, previous, number, cursor = [], first, 0, start
    while cursor < len(events):
        current_page, _, uid = events[cursor]
        if uid is None or (cursor > start and _review_header(units[uid]['grid'])):
            break
        entries = ranges[uid]
        grid = units[uid]['grid']
        if [entry['row_start'] for entry in entries] != list(range(grid['row_count'])):
            pages_to_check.add(current_page)
            return cursor + 1, []
        if cursor > start:
            leading = next((c['text'].strip() for c in entries[0]['cells'] if c['column'] == sequence), '')
            if (current_page != page + 1 or not _same_columns(units[previous], units[uid])
                    or (leading and leading != str(number + 1))):
                if not leading and rows:
                    rows.pop()
                    pages_to_check.update((page, current_page))
                break
        ref = {'source_index_ref': index_ref, 'unit_id': uid}
        entries = entries[1:] if cursor == start else entries
        for i, entry in enumerate(entries):
            cells = {cell['column']: cell for cell in entry['cell_intervals']}
            label = cells.get(sequence, {}).get('text', '').strip()
            pieces = {col: _excerpt(ref, fragment(entry, cell['start'], cell['end']))
                      for col, cell in cells.items() if col != sequence and cell['text'].strip()}
            if (len(cells) != grid['column_count'] or any(c['row_span'] != 1 or c['col_span'] != 1 for c in cells.values())):
                pages_to_check.add(current_page)
                number = 0
                continue
            if label.isascii() and label.isdecimal() and label == str(int(label)) and factor in pieces and standard in pieces:
                if number and int(label) != number + 1:
                    pages_to_check.add(current_page)
                number = int(label)
                rows.append({col: [(piece, cells[col]['text'])] for col, piece in pieces.items()})
            elif (cursor > start and i == 0 and not label and pieces and rows and number
                  and all(col in rows[-1] and not rows[-1][col][-1][1].rstrip().endswith(('。', '；', '！', '？'))
                          for col in pieces)
                  and (len(entries) == 1 or any(c['column'] == sequence and c['text'].strip() == str(number + 1)
                                                for c in entries[1]['cells']))):
                for col, piece in pieces.items():
                    rows[-1][col].append((piece, cells[col]['text']))
            else:
                if cursor > start and i == 0 and not label and rows and number:
                    rows.pop()
                    pages_to_check.add(page)
                pages_to_check.add(current_page)
                number = 0
        previous, page = uid, current_page
        cursor += 1
    grouped = [[part for col in sorted(row) for part, _ in row[col]] for row in rows]
    return cursor, grouped


def _criteria(document, chapter, index, index_ref):
    events = _events(document, chapter)
    if not events:
        return [], f'无法唯一定位同文档的{chapter}评标办法。'
    units = {u['unit_id']: u for u in index.raw['units'] if u.get('grid')}
    ranges, prose = defaultdict(list), defaultdict(list)
    for entry in index.ranges:
        if entry.get('text_basis') == 'grid_row':
            ranges[entry['unit_id']].append(entry)
        else:
            page = (entry.get('physical_locator') or entry['locator']).get('page_ordinal')
            prose[page, _compact(entry['text'])].append(entry)
    missing = set(document.get('unread_pages', [])) & set(range(events[0][0], events[-1][0] + 1))
    rows, context, pos = [], [], 0
    price_pending = False
    while pos < len(events):
        page, text, uid = events[pos]
        if uid and _review_header(units[uid]['grid']):
            pos, added = _table_group(events, pos, units, ranges, index_ref, missing)
            rows.extend((context, pieces) for pieces in added)
            context = []
        elif not uid and _PRICE.fullmatch(_compact(text)):
            # Collect this printed scoring block, including a formula continued on the next page.
            start = pos
            pos += 1
            while pos < len(events) and not events[pos][2] and not re.match(r'^\d+(?:[.．]\d+)*[.．、]?\s+[\u3400-\u9fff]', events[pos][1]):
                pos += 1
            block = events[start:pos]
            excerpts = []
            for pg, printed, _ in block:
                reference = _printed_ref(index_ref, prose[pg, _compact(printed)])
                if reference is None:
                    break
                excerpts.append(reference)
            if len(excerpts) == len(block) and len(excerpts) > 1:
                rows.append(([], excerpts))
            else:
                price_pending = True
                missing.update(pg for pg, _, _ in block)
            context = []
        else:
            group = _GROUP.fullmatch(_compact(text))
            if not uid and (group or re.fullmatch(r'满分[：:]\d+(?:\.\d+)?分', _compact(text))):
                if group:
                    context = []
                reference = _printed_ref(index_ref, prose[page, _compact(text)])
                if reference:
                    context.append(reference)
                else:
                    missing.add(page)
            elif uid or not (_compact(text) == '评标办法前附表' or re.fullmatch(r'第[一二三四五六七八九十0-9]+卷', _compact(text))):
                context = []
                missing.add(page)
            pos += 1
    pages = '、'.join(str(i + 1) for i in sorted(missing))
    detail = f'{chapter}第{pages}页含表外条文或未核实的表行，请逐项核对适用范围及接续。' if missing else ''
    if price_pending:
        detail += '报价评审原文未能完整绑定，请核对该评分段及公式。'
    return rows, detail


def bind_evaluation_forms(artifacts, outline, compiled, nodes, documents):
    by_id = {d['document_id']: d for d in documents}
    repository = EvidenceRepository(artifacts)
    for ch in compiled['chapters']:
        doc = by_id.get((ch.get('heading') or {}).get('document_id'))
        if doc is None or not ch.get('body_windows'):
            continue
        windows = [doc['pages'][page].splitlines()[start:end + 1] for doc_id, page, start, end in ch['body_windows']
                   if doc_id == doc['document_id']]
        sources = {name for window in windows for name in _MANDATE.findall(''.join(_compact(line) for line in window))}
        if not sources:
            continue
        candidates = []
        for target in nodes[ch['id']]['targets']:
            for part in target.get('template_refs', []):
                ref = part['source_ref']
                if doc.get('template_parts', {}).get(ref['unit_id'], {}).get('source_ref') != ref:
                    continue
                index = repository.source_index(ref['source_index_ref'])
                unit = next((u for u in index.raw['units'] if u['unit_id'] == ref['unit_id']), None)
                if unit and unit.get('grid') and (layout := _layout(part, unit['grid'])):
                    candidates.append((target, layout, index))
        detail = '无法唯一核实来源章或原表的条款、应答、证明列及重复填写行。'
        tid = None
        if len(candidates) == len(sources) == 1:
            target, layout, index = candidates[0]
            tid = target['target_id']
            rows, detail = _criteria(doc, sources.pop(), index, layout['source_ref']['source_index_ref'])
            if rows:
                target['response_table'] = {'native_layout': layout, 'rows': [
                    {'row_id': response_row_id(tid, refs, [], context_source_excerpts=context, native_layout=layout),
                     'source_excerpts': refs, 'context_source_excerpts': context, 'rule_refs': []}
                    for context, refs in rows]}
            elif not detail:
                detail = '指定评标章中没有可核实的编号条款。'
        if detail:
            outline['issues'].append({'code': 'outline_directory_response_form_unconfirmed', 'rule_refs': [],
                                      'target_id': tid, 'detail': f'「{ch["title"]}」原式逐条响应待核：{detail}'})
