"""Project frozen parser units and PDF geometry onto physical source lines."""
from copy import deepcopy
from re import compile as _compile
from typing import cast

from docreader.tender.directory.source_binding import _compact
from docreader.tender.evidence.table_grid import native_header_count


def _unit_lines(unit, recognized: str | None = ''):
    """Grid text is cleared on native units, so rows are read from the canonical cells."""
    text = unit.get('text') or ''
    if not text.strip():
        text = recognized or ''
    if text.strip():
        return text.splitlines()
    rows = {}
    for cell in (unit.get('grid') or {}).get('cells') or []:
        rows.setdefault(cell.get('row'), []).append(cell)
    lines = []
    for row in sorted(row for row in rows if row is not None):
        ordered = sorted(rows[row], key=lambda cell: cell.get('column') or 0)
        lines.append('\t'.join(cell.get('text') or '' for cell in ordered))
    return lines


_USABLE_TEXT = _compile(r'[\u4e00-\u9fffA-Za-z]')


def _reading_pages(artifacts, raw):
    """PDF directory text is the physical page in visual order, indent included."""
    layout, problem = _layout_pages(artifacts, raw)
    if layout is not None:
        pages, issues, unread = _ocr_unreadable_pages(artifacts, raw, layout)
        pdf_bytes = _pdf_bytes(artifacts, raw)
        owners = _bind_grid_lines(pages, raw.get('units') or [], pdf_bytes)
        # Request lines stay on the layout text. Symbol and literal presentation
        # are body projections, so a saved directory receipt still matches.
        projection, body_issues = _body_projections(pages, raw, _layout_word_pages(pdf_bytes))
        raw['body_projection'] = projection
        return pages, owners, body_issues + issues, unread
    texts, issues, unread = _image_texts(artifacts, raw)
    attachments = raw.get('embedded_sources') or {}
    units = [unit for unit in raw.get('units') or [] if unit['unit_id'] not in attachments]
    pages, owners = _project_units(units, texts)
    if problem:
        issues.insert(0, {'code': 'outline_directory_layout_rejected', 'detail': problem})
    return pages, owners, issues, unread


def _layout_word_pages(pdf_bytes):
    """Poppler word boxes in top-left coordinates, one entry per page."""
    if not pdf_bytes:
        return None
    from pathlib import Path
    from subprocess import run
    from tempfile import TemporaryDirectory

    with TemporaryDirectory() as directory:
        path = Path(directory) / 'source.pdf'
        path.write_bytes(pdf_bytes)
        extracted = run(['pdftotext', '-bbox', '-enc', 'UTF-8', str(path), '-'], capture_output=True, check=False)
    if extracted.returncode != 0:
        return None
    xhtml = extracted.stdout.decode('utf-8', errors='replace')
    pages = []
    for part in xhtml.split('<page ')[1:]:
        tag, _, rest = part.partition('>')
        height = _attribute(tag, 'height')
        if height is None:
            return None
        pages.append((_bbox_word_boxes(rest.split('</page>')[0]), float(height)))
    return pages or None


def _visual_word_lines(word_boxes):
    """Group Poppler words into top-to-bottom lines. Whitespace inside a word is already gone."""
    pending = []
    for word in word_boxes or []:
        if not isinstance(word, tuple) or len(word) < 5 or not word[4]:
            continue
        left, top, right, bottom = word[:4]
        if not all(isinstance(value, (int, float)) for value in (left, top, right, bottom)):
            continue
        if right < left or bottom < top:
            continue
        pending.append((float(left), float(top), float(right), float(bottom), word[4]))
    pending.sort(key=lambda word: ((word[1] + word[3]) / 2, word[0]))
    rows = []
    for word in pending:
        center = (word[1] + word[3]) / 2
        if rows and abs(rows[-1][0] - center) <= _SAME_LINE:
            rows[-1][1].append(word)
        else:
            rows.append([center, [word]])
    return [sorted(words, key=lambda word: word[0]) for _center, words in rows]


def _word_match_key(text):
    """Poppler drops a literal U+FFFE, so it cannot separate two otherwise identical lines."""
    return ''.join(char for char in _compact(text) if char != '\ufffe')


def _align_word_spans(line, words):
    """Map compacted words onto the original layout line, keeping its spaces and marks."""
    def skip(cursor, marks):
        while cursor < len(line) and (line[cursor].isspace() or (marks and line[cursor] == '\ufffe')):
            cursor += 1
        return cursor

    cursor, spans = 0, []
    for word in words:
        if not isinstance(word, str) or not word:
            return None
        if word == '\ufffe':
            cursor = skip(cursor, False)
            if cursor >= len(line) or line[cursor] != '\ufffe':
                return None
            spans.append((cursor, cursor + 1))
            cursor += 1
            continue
        cursor = skip(cursor, True)
        if line[cursor:cursor + len(word)] != word:
            return None
        spans.append((cursor, cursor + len(word)))
        cursor += len(word)
    if any(not char.isspace() and char != '\ufffe' for char in line[cursor:]):
        return None
    return spans


def _pair_layout_words(lines, visual_lines):
    from collections import defaultdict

    layout_keys, visual_keys = defaultdict(list), defaultdict(list)
    for index, line in enumerate(lines):
        key = _word_match_key(line)
        if key:
            layout_keys[key].append(index)
    for index, words in enumerate(visual_lines):
        visual_keys[_word_match_key(''.join(word[4] for word in words))].append(index)
    pairs = {}
    for key, layout_ids in layout_keys.items():
        visual_ids = visual_keys.get(key, [])
        if len(layout_ids) != len(visual_ids):
            continue
        for layout_id, visual_id in zip(layout_ids, visual_ids):
            spans = _align_word_spans(lines[layout_id], [word[4] for word in visual_lines[visual_id]])
            if spans is None:
                continue
            pairs[layout_id] = list(zip(visual_lines[visual_id], spans))
    return pairs


def _glyph_poppler_box(glyph, page_height):
    if not isinstance(glyph, dict):
        return None
    if any(not isinstance(glyph.get(key), (int, float)) for key in ('left', 'bottom', 'right', 'top')):
        return None
    left, bottom, right, top = (float(glyph[key]) for key in ('left', 'bottom', 'right', 'top'))
    if right < left or top < bottom:
        return None
    return left, page_height - top, right, page_height - bottom


def _box_contains(word, x_coord, y_coord, slack=2.0):
    left, top, right, bottom, _text = word
    return left - slack <= x_coord <= right + slack and top - slack <= y_coord <= bottom + slack


def _glyph_layout_offset(lines, glyph, pairs, page_height):
    box = _glyph_poppler_box(glyph, page_height)
    raw = glyph.get('raw_symbol') if isinstance(glyph, dict) else None
    if box is None or not isinstance(raw, str) or len(raw) != 1:
        return None
    center_x, center_y = (box[0] + box[2]) / 2, (box[1] + box[3]) / 2
    hits = []
    for line_no, items in pairs.items():
        for word, (start, _end) in items:
            if not _box_contains(word, center_x, center_y):
                continue
            indexes = [index for index, char in enumerate(word[4]) if char == raw]
            offset = start + indexes[0] if len(indexes) == 1 else None
            if offset is None or not 0 <= offset < len(lines[line_no]) or lines[line_no][offset] != raw:
                continue
            hits.append((line_no, offset))
    return hits[0] if len(hits) == 1 else None


def bind_symbol_edits(lines, glyphs, word_boxes, page_height, raw=None):
    """Bind a verified glyph to one original layout offset. Stream order is not a position."""
    if not isinstance(page_height, (int, float)) or page_height <= 0:
        return []
    pairs = _pair_layout_words(lines, _visual_word_lines(word_boxes))
    placed, blocked = {}, set()
    for glyph in glyphs or []:
        found = _glyph_layout_offset(lines, glyph, pairs, page_height)
        if found is None:
            continue
        if found in placed or found in blocked:
            placed.pop(found, None)
            blocked.add(found)
            continue
        placed[found] = glyph
    edits = []
    source = raw or {}
    for (line_no, offset), glyph in placed.items():
        char = glyph.get('raw_symbol')
        meaning = _verified_symbol_meaning(glyph, char, source) if isinstance(char, str) else None
        if meaning and meaning != char:
            edits.append((line_no, offset, meaning))
    return sorted(edits)


def _normalize_layout_symbols(pages, raw):
    """Reuse frozen embedded-font proof; a private code point alone has no meaning."""
    from collections import defaultdict
    from docreader.parser.pdf_symbols import is_private_symbol

    proofs = defaultdict(list)
    for item in (raw.get('source_contract') or {}).get('glyph_normalizations', []) or []:
        if not isinstance(item, dict):
            continue
        page, char = item.get('page_ordinal'), item.get('raw_symbol')
        if type(page) is int and 0 <= page < len(pages) and isinstance(char, str) and is_private_symbol(char):
            proofs[page, char].append(item)
    result = list(pages)
    for (page, char), items in proofs.items():
        indices = [item.get('char_index') for item in items]
        if (any(type(index) is not int or index < 0 for index in indices)
                or len(set(indices)) != len(items) or pages[page].count(char) != len(items)):
            continue
        items = sorted(items, key=lambda item: item.get('char_index') if type(item.get('char_index')) is int else 10**9)
        if len(items) != pages[page].count(char):
            continue
        replacements = {}
        for occurrence, item in enumerate(items):
            mapped = _verified_symbol_meaning(item, char, raw)
            if mapped:
                replacements[occurrence] = mapped
        if replacements:
            result[page] = _replace_occurrences(result[page], char, replacements)
    issues = [{'code': 'outline_directory_symbol_unconfirmed',
               'detail': f'第{page + 1}页的私用符号未通过来源字体证据核对，原字保留；请对照原件确认符号含义并修正Word显示。'}
              for page, text in enumerate(result) if any(is_private_symbol(char) for char in text)]
    return result, issues


def _literal_character_pieces(raw_text, presentation, stored):
    """One contribution per source code point. A stored list comes from the glyph flags."""
    if (isinstance(stored, list) and len(stored) == len(raw_text)
            and all(isinstance(piece, str) for piece in stored)):
        return stored
    return _align_literal_pieces(raw_text, presentation)


def _align_literal_pieces(raw_text, presentation):
    """Pair each source character with the text it contributes.

    An old receipt has no per-glyph pieces. U+FFFE may contribute a hyphen or nothing.
    A source hyphen stays a hyphen. The match has to consume the whole presentation.
    The search is iterative so a long legal line cannot exhaust the call stack.
    """
    if not isinstance(raw_text, str) or not isinstance(presentation, str):
        return None
    cursors = {0}
    steps = []
    for char in raw_text:
        step = {}
        for cursor in cursors:
            options = []
            if char == '\ufffe':
                if cursor < len(presentation) and presentation[cursor] == '-':
                    options.append((cursor + 1, '-'))
                options.append((cursor, ''))
            elif cursor < len(presentation) and presentation[cursor] == char:
                options.append((cursor + 1, char))
            for new_cursor, piece in options:
                if new_cursor not in step:
                    step[new_cursor] = (cursor, piece)
        if not step:
            return None
        steps.append(step)
        cursors = set(step)
    if len(presentation) not in cursors:
        return None
    pieces = []
    cursor = len(presentation)
    for step in reversed(steps):
        cursor, piece = step[cursor]
        pieces.append(piece)
    pieces.reverse()
    return pieces


def _compose_original_line(original, spans, symbols):
    """Apply literal and symbol edits from the original character offsets, then render once."""
    from docreader.parser.pdf_symbols import is_private_symbol

    pieces = list(original)
    for start, literal_pieces in spans:
        if not isinstance(start, int) or start < 0 or start + len(literal_pieces) > len(original):
            continue
        for offset, piece in enumerate(literal_pieces):
            pieces[start + offset] = piece
    for offset, meaning in symbols.items():
        if isinstance(offset, int) and 0 <= offset < len(original) and is_private_symbol(original[offset]):
            pieces[offset] = meaning
    return ''.join(pieces)


def _body_projections(pages, raw, word_pages=None):
    """One body line: symbols and literal presentation merge. Layout pages stay intact."""
    from docreader.parser.pdf_symbols import is_private_symbol

    issues = []
    geometry = bool(word_pages)
    literal_pieces = {}
    if geometry:
        bodies = [page.splitlines() for page in pages]
    else:
        replaced, symbol_issues = _normalize_layout_symbols(list(pages), raw)
        issues.extend(symbol_issues)
        bodies = []
        for original, shown in zip(pages, replaced):
            before, after = original.splitlines(), shown.splitlines()
            bodies.append(list(after if len(after) == len(before) else before))
    units = {unit.get('unit_id'): unit for unit in raw.get('units') or []}
    grouped = {}
    for unit_id, mapping in (raw.get('literal_units') or {}).items():
        if not isinstance(mapping, dict) or 'presentation' not in mapping:
            continue
        unit = units.get(unit_id) or {}
        page = mapping.get('page_ordinal')
        raw_text = unit.get('text') or ''
        if not isinstance(page, int) or page < 0 or page >= len(pages) or not raw_text:
            continue
        grouped.setdefault((page, raw_text), []).append((unit, mapping))
    for (page, raw_text), pairs in grouped.items():
        lines = pages[page].splitlines()
        exact, partial = [], []
        for index, line in enumerate(lines):
            whole = _whole_line_offset(line, raw_text)
            if whole is not None:
                exact.append((index, whole))
            else:
                found = line.find(raw_text)
                if found >= 0:
                    partial.append((index, found))
        # A whole source line, ignoring layout indent, is claimed before a shorter copy inside a longer line.
        if len(exact) == len(pairs):
            hits = exact
        elif len(exact) < len(pairs) and len(exact) + len(partial) == len(pairs):
            hits = sorted(exact + partial)
        else:
            hits = None
        pairs.sort(key=lambda pair: _literal_position(pair[0], pair[1]))
        if hits is None:
            for line_no, _start in exact + partial:
                issues.append({'code': 'outline_directory_literal_pending',
                               'detail': f'第{page + 1}页第{line_no + 1}行的重复原字无法按来源位置对应，正文保留版式行并待核。'})
            continue
        for (line_no, start), (unit, mapping) in zip(hits, pairs):
            presentation = mapping.get('presentation') or ''
            if geometry:
                pieces = _literal_character_pieces(raw_text, presentation, mapping.get('character_pieces'))
                if pieces is not None:
                    literal_pieces.setdefault((page, line_no), []).append((start, pieces))
            else:
                presentation = _present_verified_symbols(
                    presentation, page, raw, mapping.get('char_indices') or [])
                symbol = bodies[page][line_no]
                bodies[page][line_no] = symbol[:start] + presentation + symbol[start + len(raw_text):]
            if mapping.get('presentation_pending'):
                issues.append({'code': 'outline_directory_literal_pending',
                               'detail': f'第{page + 1}页第{line_no + 1}行含未证实的原字占位，正文已省略该字符，请对照原件核对。'})
    if geometry:
        glyphs = [item for item in (raw.get('source_contract') or {}).get('glyph_normalizations', []) or []
                  if isinstance(item, dict)]
        originals = [page.splitlines() for page in pages]
        for page, lines in enumerate(bodies):
            boxes, height = word_pages[page] if page < len(word_pages) else ([], None)
            source_lines = originals[page] if page < len(originals) else []
            symbols = {}
            for line_no, offset, meaning in bind_symbol_edits(
                    source_lines, [item for item in glyphs if item.get('page_ordinal') == page], boxes, height, raw):
                symbols.setdefault(line_no, {})[offset] = meaning
            for line_no, source in enumerate(source_lines):
                spans = literal_pieces.get((page, line_no), [])
                edits = symbols.get(line_no, {})
                if spans or edits:
                    lines[line_no] = _compose_original_line(source, spans, edits)
        issues.extend({'code': 'outline_directory_symbol_unconfirmed',
                       'detail': f'第{page + 1}页的私用符号未通过来源字体证据核对，原字保留；请对照原件确认符号含义并修正Word显示。'}
                      for page, lines in enumerate(bodies) if any(is_private_symbol(char) for line in lines for char in line))
    projection = []
    for page, (original, shown_lines) in enumerate(zip(pages, bodies)):
        for line, (raw_line, body_line) in enumerate(zip(original.splitlines(), shown_lines)):
            pending = any(issue['code'] == 'outline_directory_literal_pending' and f'第{page + 1}页第{line + 1}行' in issue['detail']
                          for issue in issues)
            if raw_line != body_line or pending:
                projection.append({'page': page, 'line': line, 'text': body_line, 'pending': pending})
    return projection, issues


def _whole_line_offset(line, raw_text):
    """Offset of a whole source line. Extra leading layout spaces are allowed; source spaces stay in the match."""
    if not raw_text or not isinstance(line, str) or not line.endswith(raw_text):
        return None
    prefix = line[:-len(raw_text)]
    if prefix.strip(' ') != '':
        return None
    return len(prefix)


def _literal_position(unit, mapping):
    """Visual order, independent of the frozen object-key sort."""
    locator = (unit or {}).get('physical_locator') or (unit or {}).get('locator') or {}
    top = locator.get('top')
    left = locator.get('left')
    chars = mapping.get('char_indices') or []
    return (
        -(float(top) if isinstance(top, (int, float)) else 0.0),
        float(left) if isinstance(left, (int, float)) else 0.0,
        min(chars) if chars else 0,
    )


def _verified_symbol_meaning(item, char, raw):
    from docreader.parser.pdf_symbols import verified_symbol

    if not isinstance(item.get('font_name'), str) or not isinstance(item.get('glyph_name'), str):
        return None
    font_sha = item.get('font_sha256', '')
    binding = item.get('pdf_glyph_binding')
    revision = (raw.get('source_contract') or {}).get('document_revision')
    if binding is not None and (not isinstance(binding, dict)
                                or revision and binding.get('source_document_sha256') != revision):
        return None
    if not isinstance(font_sha, str) or not _compile(r'[0-9a-f]{64}').fullmatch(font_sha):
        return None
    mapped = verified_symbol(item.get('font_name', ''), ord(char), [item.get('glyph_name')], font_sha,
                             glyph_binding=binding)
    if not mapped or mapped[1] != item.get('normalized_symbol'):
        return None
    return mapped[1]


def _replace_occurrences(text, char, replacements):
    occurrence = 0
    characters = []
    for item in text:
        if item == char:
            characters.append(replacements.get(occurrence, item))
            occurrence += 1
        else:
            characters.append(item)
    return ''.join(characters)


def _present_verified_symbols(text, page, raw, char_indices):
    """Decode only the private glyph whose character index is inside this span."""
    from docreader.parser.pdf_symbols import is_private_symbol

    owned = {index for index in char_indices if type(index) is int}
    evidence = [item for item in (raw.get('source_contract') or {}).get('glyph_normalizations', []) or []
                if isinstance(item, dict) and item.get('page_ordinal') == page and item.get('char_index') in owned]
    shown = text
    for char in sorted({symbol for item in evidence if isinstance(symbol := item.get('raw_symbol'), str)}):
        if not is_private_symbol(char) or char not in shown:
            continue
        items = sorted((item for item in evidence if item.get('raw_symbol') == char),
                       key=lambda item: item['char_index'])
        if len(items) != shown.count(char):
            continue
        replacements = {}
        for occurrence, item in enumerate(items):
            meaning = _verified_symbol_meaning(item, char, raw)
            if meaning:
                replacements[occurrence] = meaning
        shown = _replace_occurrences(shown, char, replacements)
    return shown


def _layout_decoration(pages):
    from docreader.parser.continuation import mark_layout_decoration

    marked = mark_layout_decoration(pages)
    # Decoration is a parallel flag. The layout strings are the directory lines.
    if [len(flags) for flags in marked] != [len(page.splitlines()) for page in pages]:
        return [[] for _ in pages]
    return marked


def _document_continuations(raw, pages, unread_pages):
    from docreader.parser.continuation import mark_layout_decoration, paragraph_continuations

    table_links = list((raw.get('metadata') or {}).get('table_continuations') or [])
    unread = set(unread_pages or [])
    decoration = mark_layout_decoration(pages)
    described = []
    for number, page in enumerate(pages):
        flags = decoration[number] if number < len(decoration) else []
        described.append({'page': number, 'scanned': number in unread, 'lines': [
            {'text': text, 'decoration': bool(flags[index]) if index < len(flags) else False}
            for index, text in enumerate(page.splitlines())]})
    return [*table_links, *paragraph_continuations(described)]


def _layout_pages(artifacts, raw):
    ref = raw.get('original_ref')
    if not isinstance(ref, dict):
        return None, None
    try:
        data = artifacts.read_bytes(ref)
    except (OSError, KeyError, ValueError):
        return None, None
    if not data.startswith(b'%PDF'):
        return None, None
    from pathlib import Path
    from subprocess import run
    from tempfile import TemporaryDirectory

    with TemporaryDirectory() as directory:
        path = Path(directory) / 'source.pdf'
        path.write_bytes(data)
        info = run(['pdfinfo', str(path)], capture_output=True, check=False)
        extracted = run(['pdftotext', '-layout', '-enc', 'UTF-8', str(path), '-'], capture_output=True, check=False)
    if info.returncode != 0 or extracted.returncode != 0:
        return None, '版式文字未能读出，改用解析单元'
    count = next((int(line.split(':', 1)[1]) for line in info.stdout.decode('utf-8', errors='replace').splitlines()
                  if line.startswith('Pages:')), None)
    text = extracted.stdout.decode('utf-8', errors='replace')
    if not text.endswith('\f'):
        text += '\f'
    pages = text[:-1].split('\f')
    if count is None or len(pages) != count:
        return None, '版式页数与原件不一致，改用解析单元'
    return pages, None


def _ocr_unreadable_pages(artifacts, raw, pages):
    """Keep a short real title. Recognize only a physical page with no usable text."""
    issues, unread = [], []
    ref = raw.get('original_ref')
    for index, page in enumerate(pages):
        if _USABLE_TEXT.search(page):
            continue
        recognized = _render_page(artifacts, ref, index)
        if recognized and _USABLE_TEXT.search(recognized):
            pages[index] = recognized
            issues.append({'code': 'outline_directory_ocr_unconfirmed',
                           'detail': f'第{index + 1}页没有文字层，由 tesseract 识别，需人工核对'})
        else:
            unread.append(index)
    return pages, issues, unread


def _render_page(artifacts, ref, index):
    from pathlib import Path
    from subprocess import run
    from tempfile import TemporaryDirectory

    try:
        data = artifacts.read_bytes(ref)
    except (OSError, KeyError, ValueError):
        return ''
    number = str(index + 1)
    with TemporaryDirectory() as directory:
        path = Path(directory) / 'source.pdf'
        path.write_bytes(data)
        prefix = Path(directory) / 'page'
        rendered = run(['pdftocairo', '-png', '-r', '300', '-f', number, '-l', number, '-singlefile',
                        str(path), str(prefix)], capture_output=True, check=False)
        image = prefix.with_suffix('.png')
        if rendered.returncode != 0 or not image.is_file():
            return ''
        return _tesseract(image.read_bytes())


def _bind_grid_lines(pages, units, pdf_bytes=None):
    """Locate a native grid from layout lines, or from ruled bands when one row is split."""
    owners = [[None] * len(page.splitlines()) for page in pages]
    pending = []
    for unit in units:
        if not unit.get('grid'):
            continue
        page = (unit.get('locator') or {}).get('page_ordinal')
        if not isinstance(page, int) or page < 0 or page >= len(pages):
            continue
        rows = _substantive_rows(unit)
        if not rows:
            continue
        found = _bind_rows_on_lines(pages[page].splitlines(), rows)
        if found:
            _own(owners, page, found, unit.get('unit_id'))
        else:
            pending.append((page, unit, rows))
    if pdf_bytes:
        _bind_grid_geometry(pages, owners, units, pdf_bytes)
    if pdf_bytes and pending:
        _bind_ruled_rows(pages, owners, pending, pdf_bytes)
    return owners


def _bind_grid_geometry(pages, owners, units, pdf_bytes):
    """Bind exact visual text lines to PDF table bounds; never infer from cell words."""
    from pathlib import Path
    from subprocess import run
    from tempfile import TemporaryDirectory

    grouped = {}
    for unit in units:
        loc = unit.get('locator') or {}
        page = loc.get('page_ordinal')
        if unit.get('grid') and isinstance(page, int) and all(
                isinstance(loc.get(key), (int, float)) for key in ('left', 'right', 'top', 'bottom')):
            grouped.setdefault(page, []).append(unit)
    with TemporaryDirectory() as directory:
        path = Path(directory) / 'source.pdf'
        path.write_bytes(pdf_bytes)
        for page, tables in grouped.items():
            if page < 0 or page >= len(pages):
                continue
            number = str(page + 1)
            result = run(['pdftotext', '-bbox', '-enc', 'UTF-8', '-f', number, '-l', number, str(path), '-'],
                         capture_output=True, check=False)
            if result.returncode:
                continue
            content = result.stdout.decode('utf-8', errors='replace')
            page_tag = content.partition('<page ')[2].partition('>')[0]
            height = _attribute(page_tag, 'height')
            if height is None:
                continue
            height = float(height)
            boxes = _bbox_word_boxes(content)
            visual = []
            words = [((left + right) / 2, (top + bottom) / 2, text)
                     for left, top, right, bottom, text in boxes]
            for x, y, text in sorted(words, key=lambda word: (word[1], word[0])):
                if visual and abs(visual[-1][0] - y) < _SAME_LINE:
                    visual[-1][1].append((x, text))
                else:
                    visual.append((y, [(x, text)]))
            by_text = {}
            for y, words in visual:
                words.sort()
                by_text.setdefault(_compact(''.join(word for _, word in words)), []).append((y, words))
            used, overlap = {}, None
            occurrences = {}
            for line in pages[page].splitlines():
                key = _compact(line)
                occurrences[key] = occurrences.get(key, 0) + 1
            for line_no, line in enumerate(pages[page].splitlines()):
                key = _compact(line)
                if not key:
                    continue
                index = used.get(key, 0)
                used[key] = index + 1
                candidates = by_text.get(key, [])
                if len(candidates) >= occurrences[key]:
                    physical = candidates if len(candidates) > occurrences[key] else candidates[index:index + 1]
                    matched = [_grid_center_owner(y, words, tables, height) for y, words in physical]
                    if matched and None not in matched and len(set(matched)) == 1:
                        owners[page][line_no] = matched[0]
                if owners[page][line_no] is not None or occurrences[key] != 1:
                    continue
                if overlap is None:
                    overlap = _overlap_word_lines(boxes)
                candidates = overlap.get(key, {})
                if len(candidates) != 1:
                    continue
                candidate = next(iter(candidates.values()))
                owner = _grid_word_owner(candidate, tables, height)
                if owner is not None:
                    owners[page][line_no] = owner


def _grid_center_owner(y, words, tables, height):
    matches = []
    for unit in tables:
        loc = unit['locator']
        if (height - loc['top'] - 1 <= y <= height - loc['bottom'] + 1
                and all(loc['left'] - 1 <= x <= loc['right'] + 1 for x, _ in words)):
            matches.append(unit['unit_id'])
    return matches[0] if len(matches) == 1 else None


def _grid_word_owner(words, tables, height):
    if (max(word[1] for word in words) >= min(word[3] for word in words)
            or any(left[2] > right[0] for left, right in zip(words, words[1:]))):
        return None
    matches = []
    for unit in tables:
        loc = unit['locator']
        if all(loc['left'] - 1 <= left <= right <= loc['right'] + 1
               and height - loc['top'] - 1 <= top <= bottom <= height - loc['bottom'] + 1
               for left, top, right, bottom, _ in words):
            matches.append(unit['unit_id'])
    return matches[0] if len(matches) == 1 else None


def _bind_rows_on_lines(lines, rows):
    found, cursor = [], 0
    for cells in rows:
        located = next((offset for offset in range(cursor, len(lines)) if _line_has_cells(lines[offset], cells)), None)
        if located is None:
            return []
        found.append(located)
        cursor = located + 1
    return found


def _own(owners, page, offsets, unit_id):
    for offset in offsets:
        if owners[page][offset] is None:
            owners[page][offset] = unit_id


def _pdf_bytes(artifacts, raw):
    ref = raw.get('original_ref')
    if artifacts is None or not isinstance(ref, dict):
        return None
    try:
        data = artifacts.read_bytes(ref)
    except (OSError, KeyError, ValueError):
        return None
    return data if data.startswith(b'%PDF') else None


_RULE_TOLERANCE = 4.0


_RULE_MIN_LENGTH = 5.0


_RULE_MAX_THICKNESS = 1.5


_SAME_LINE = 3.0


def _numbers(text):
    values, current = [], ''
    for char in text:
        if char.isdigit() or char in '.-':
            current += char
            continue
        if current not in {'', '-', '.', '-.'}:
            values.append(float(current))
        current = ''
    if current not in {'', '-', '.', '-.'}:
        values.append(float(current))
    return values


def _attribute(element, name):
    token = name + '="'
    start = element.find(token)
    if start < 0:
        return None
    start += len(token)
    end = element.find('"', start)
    return None if end < 0 else element[start:end]


def _svg_rules(svg):
    horizontal, vertical = [], []
    for part in svg.split('<path')[1:]:
        element = part[:part.find('>') if '>' in part else len(part)]
        path = _attribute(element, 'd')
        if not path or 'C' in path or 'Q' in path:
            continue
        matrix = _numbers(_attribute(element, 'transform') or '')
        if len(matrix) != 6:
            matrix = [1, 0, 0, 1, 0, 0]
        points = []
        raw = _numbers(path)
        for index in range(0, len(raw) - 1, 2):
            x, y = raw[index], raw[index + 1]
            points.append((matrix[0] * x + matrix[2] * y + matrix[4], matrix[1] * x + matrix[3] * y + matrix[5]))
        stroked = (_attribute(element, 'stroke') or 'none') != 'none' and 'stroke=' in element

        def push(start, end, stroked=stroked):
            x1, y1 = start
            x2, y2 = end
            if abs(y1 - y2) < 0.5 and abs(x1 - x2) > _RULE_MIN_LENGTH:
                horizontal.append((min(x1, x2), max(x1, x2), y1))
            elif abs(x1 - x2) < 0.5 and abs(y1 - y2) > _RULE_MIN_LENGTH:
                vertical.append((min(y1, y2), max(y1, y2), x1))

        if stroked:
            for index in range(len(points) - 1):
                push(points[index], points[index + 1])
        elif len(points) >= 4:
            xs, ys = [point[0] for point in points], [point[1] for point in points]
            left, right, top, bottom = min(xs), max(xs), min(ys), max(ys)
            if bottom - top < _RULE_MAX_THICKNESS:
                push((left, (top + bottom) / 2), (right, (top + bottom) / 2))
            elif right - left < _RULE_MAX_THICKNESS:
                push(((left + right) / 2, top), ((left + right) / 2, bottom))
    return horizontal, vertical


def _bbox_words(xhtml):
    return [((left + right) / 2, (top + bottom) / 2, text)
            for left, top, right, bottom, text in _bbox_word_boxes(xhtml)]


def _bbox_word_boxes(xhtml):
    words = []
    for part in xhtml.split('<word ')[1:]:
        element = part[:part.find('>') if '>' in part else len(part)]
        box = [_attribute(element, name) for name in ('xMin', 'yMin', 'xMax', 'yMax')]
        if any(value is None for value in box):
            continue
        end = part.find('</word>')
        text = part[part.find('>') + 1:end if end >= 0 else len(part)]
        for old, new in (('&lt;', '<'), ('&gt;', '>'), ('&quot;', '"'), ('&apos;', "'"), ('&amp;', '&')):
            text = text.replace(old, new)
        x1, y1, x2, y2 = (float(cast(str, value)) for value in box)
        words.append((x1, y1, x2, y2, _compact(text)))
    return [word for word in words if word[4]]


def _overlap_word_lines(boxes):
    """Index physical word groups once; neighbouring lines in one column cannot merge."""
    events, active, result = {}, set(), {}
    for index, (_, top, _, bottom, _) in enumerate(boxes):
        if bottom <= top:
            continue
        events.setdefault(top, [[], []])[0].append(index)
        events.setdefault(bottom, [[], []])[1].append(index)
    for position in sorted(events):
        started, ended = events[position]
        active.difference_update(ended)
        active.update(started)
        if not active:
            continue
        words = sorted((boxes[index] for index in active), key=lambda word: word[0])
        if any(left[2] > right[0] for left, right in zip(words, words[1:])):
            continue
        key = ''.join(word[4] for word in words)
        result.setdefault(key, {})[tuple(sorted(active))] = words
    return result


def _ruled_bands(svg, xhtml):
    horizontal, vertical = _svg_rules(svg)
    if len(horizontal) < 2 or len(vertical) < 2:
        return []
    levels = sorted({rule[2] for rule in horizontal})
    words = _bbox_words(xhtml)
    bands = []
    for top, bottom in zip(levels, levels[1:]):
        if not any(rule[0] - _RULE_TOLERANCE <= top and rule[1] + _RULE_TOLERANCE >= bottom for rule in vertical):
            continue
        inside = [word for word in words if top - _RULE_TOLERANCE <= word[1] <= bottom + _RULE_TOLERANCE]
        lines = []
        for _x, y, text in sorted(inside, key=lambda word: (word[1], word[0])):
            if lines and abs(lines[-1][0] - y) < _SAME_LINE:
                lines[-1][1].append(text)
            else:
                lines.append((y, [text]))
        bands.append({'lines': {_compact(''.join(texts)) for _y, texts in lines}})
    return [band for band in bands if band['lines']]


def _band_has_cells(band, cells):
    return all(any(cell in line for line in band['lines']) for cell in cells)


def _bind_ruled_rows(pages, owners, pending, pdf_bytes):
    """Use page rules only for a native grid whose cells are not on one layout line."""
    from pathlib import Path
    from subprocess import run
    from tempfile import TemporaryDirectory

    by_page = {}
    for page, unit, rows in pending:
        by_page.setdefault(page, []).append((unit, rows))
    with TemporaryDirectory() as directory:
        path = Path(directory) / 'source.pdf'
        path.write_bytes(pdf_bytes)
        for page, units in by_page.items():
            number = str(page + 1)
            svg = run(['pdftocairo', '-svg', '-f', number, '-l', number, str(path), '-'],
                      capture_output=True, check=False)
            words = run(['pdftotext', '-bbox', '-enc', 'UTF-8', '-f', number, '-l', number, str(path), '-'],
                        capture_output=True, check=False)
            if svg.returncode != 0 or words.returncode != 0:
                continue
            bands = _ruled_bands(svg.stdout.decode('utf-8', errors='replace'),
                                 words.stdout.decode('utf-8', errors='replace'))
            lines = pages[page].splitlines()
            for unit, rows in units:
                offsets = []
                for cells in rows:
                    band = next((item for item in bands if _band_has_cells(item, cells)), None)
                    if band is None:
                        offsets = []
                        break
                    matched = [index for index, line in enumerate(lines) if _compact(line) in band['lines']]
                    if not matched or not _line_has_cells('\n'.join(lines[index] for index in matched), cells):
                        offsets = []
                        break
                    offsets.extend(matched)
                _own(owners, page, offsets, unit.get('unit_id'))


def _substantive_rows(unit):
    grouped = {}
    for cell in (unit.get('grid') or {}).get('cells') or []:
        grouped.setdefault(cell.get('row'), []).append(cell)
    rows = []
    for row in sorted(key for key in grouped if key is not None):
        cells = [((cell.get('text') or '').strip()) for cell in sorted(grouped[row], key=lambda item: item.get('column') or 0)]
        cells = [cell for cell in cells if len(cell) >= 2]
        if cells:
            rows.append(cells)
    return rows


def _line_has_cells(line, cells):
    cursor = 0
    for cell in cells:
        found = line.find(cell, cursor)
        if found < 0:
            return False
        cursor = found + len(cell)
    return True


def _grid_parts(index, source_index_ref):
    """A complete native grid is selected with no selectors; row selectors are rejected on export."""
    parts = {}
    for unit in index.raw.get('units', []):
        if not unit.get('grid'):
            continue
        part = {'source_ref': {'source_index_ref': source_index_ref, 'unit_id': unit['unit_id']}, 'selectors': []}
        count = native_header_count(unit)
        if count is not None:
            part['header_row_count'] = count
        parts[unit['unit_id']] = part
    return parts


def _grid_catalog(index):
    catalog = []
    for unit in index.raw.get('units') or []:
        if not unit.get('grid'):
            continue
        page = (unit.get('locator') or {}).get('page_ordinal')
        rows = _substantive_rows(unit)
        if isinstance(page, int):
            catalog.append({'unit_id': unit.get('unit_id'), 'page': page, 'rows': rows,
                            'grid': deepcopy(unit['grid'])})
    return catalog


_OCR_MIN_CHARS = 20


def _native_chars(unit):
    """Characters from the text layer or native cells, never from OCR."""
    text = unit.get('text') or ''
    if not text.strip():
        text = ''.join(cell.get('text') or '' for cell in (unit.get('grid') or {}).get('cells') or [])
    return len(''.join(text.split()))


def _page_native_counts(units):
    totals = {}
    for unit in units:
        page = (unit.get('locator') or {}).get('page_ordinal')
        if isinstance(page, int):
            totals[page] = totals.get(page, 0) + _native_chars(unit)
    return totals


def _image_texts(artifacts, raw):
    """OCR only a physical page whose own text layer has fewer than 20 characters.

    Text that can be read directly stays verbatim. OCR never overwrites it, and a short
    heading that has no page number is not treated as a scan.
    """
    units = raw.get('units', [])
    counts = _page_native_counts(units)
    texts, issues, added = {}, [], {}
    for unit in units:
        page = (unit.get('locator') or {}).get('page_ordinal')
        if not isinstance(page, int) or counts.get(page, 0) >= _OCR_MIN_CHARS:
            continue
        record = (raw.get('ocr') or {}).get(unit.get('unit_id')) or {}
        if record.get('disposition'):
            continue
        vision = (record.get('text') or '').strip()
        recognized, engine = vision, '视觉模型'
        if not recognized and unit.get('kind') == 'image_region':
            image_key = (unit.get('locator') or {}).get('image_key')
            image_ref = (raw.get('images') or {}).get(image_key) if image_key else None
            if not isinstance(image_ref, dict):
                continue
            recognized = _tesseract(artifacts.read_bytes(image_ref))
            engine = 'tesseract' if recognized else '未识别'
        elif not recognized:
            continue
        if recognized:
            texts[unit['unit_id']] = recognized
            added[page] = added.get(page, 0) + len(''.join(recognized.split()))
        issues.append(_ocr_issue(unit, engine))
    unread = [page for page, count in sorted(counts.items()) if count + added.get(page, 0) < _OCR_MIN_CHARS]
    return texts, issues, unread


def _ocr_issue(unit, engine):
    page = (unit.get('locator') or {}).get('page_ordinal')
    place = f'第{page + 1}页' if isinstance(page, int) else unit.get('unit_id', '')
    return {'code': 'outline_directory_ocr_unconfirmed',
            'detail': f'{place}扫描文字由{engine}识别，需人工核对'}


def _tesseract(data):
    if not data:
        return ''
    from subprocess import run
    completed = run(['tesseract', 'stdin', 'stdout', '-l', 'chi_sim+eng', '--psm', '6'],
                    input=data, capture_output=True, check=False)
    if completed.returncode != 0:
        return ''
    return completed.stdout.decode('utf-8', errors='replace').strip()


def _project_units(units, recognized=None):
    recognized = recognized or {}
    pages, owners, current, lines, line_owners = [], [], None, [], []

    def flush():
        nonlocal lines, line_owners
        if lines:
            pages.append('\n'.join(lines))
            owners.append(line_owners)
            lines, line_owners = [], []

    for unit in units:
        page = (unit.get('locator') or {}).get('page_ordinal')
        parts = _unit_lines(unit, recognized.get(unit.get('unit_id')))
        owned = [unit.get('unit_id') if unit.get('grid') else None for _ in parts]
        if page is None:
            flush()
            current = None
            if parts:
                pages.append('\n'.join(parts))
                owners.append(owned)
            continue
        if current != page:
            flush()
            current = page
        lines.extend(parts)
        line_owners.extend(owned)
    flush()
    return pages, owners
