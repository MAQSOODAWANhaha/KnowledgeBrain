"""Assemble editable drafts and original evidence without making missing facts a gate."""

from __future__ import annotations

from collections import defaultdict
from typing import Any, cast
from ctypes import byref, c_double, c_float, c_int
from io import BytesIO
import json
from math import hypot, isfinite
import mimetypes
import re
from statistics import median
from zipfile import ZIP_DEFLATED, ZipFile

from docx import Document
from docx.enum.table import WD_CELL_VERTICAL_ALIGNMENT, WD_ROW_HEIGHT_RULE
from docx.enum.text import WD_ALIGN_PARAGRAPH, WD_LINE_SPACING, WD_TAB_ALIGNMENT, WD_TAB_LEADER
from docx.oxml import OxmlElement
from docx.oxml.ns import qn
from docx.shared import Mm, Pt
from PIL import Image, ImageOps

from docreader.tender.authoring_coverage import build_ledger, pending_outline_issues
from docreader.tender.authoring_templates import load_template_part, template_part_key
from docreader.tender.directory_compile import _native_header_count
from docreader.tender.evidence.references import EvidenceRepository
from docreader.tender.schema import SOURCE_BODY_CONTRACT
from docreader.tender.word_navigation import add_bookmark, bookmark_name


DOCX_MEDIA_TYPE = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
_XML_ILLEGAL = re.compile(r"[\x00-\x08\x0B\x0C\x0E-\x1F\uFFFE\uFFFF]")
_ENTERPRISE_SLOT = re.compile(r"保证金|签署人|签字人")
_SIGNATORY_NAME = re.compile(
    r"((?:签字或签章|签字|签章|签署人|签字人)[)）]?\s*[:：]\s*)([^\s（(）)。，,、:：]{1,12})"
)


def _label_text(cells):
    return "\n".join(text for text in cells if text.strip())


def _row_label(grid, row, column):
    return _label_text(
        cell.get("text") or ""
        for cell in grid.get("cells", [])
        if cell.get("row") == row and cell.get("column") != column
    )


def _column_header(grid, row, column):
    return _label_text(
        cell.get("text") or ""
        for cell in grid.get("cells", [])
        if cell.get("column") == column and (cell.get("row") or 0) < row
    )


def _unsupported_enterprise_slot(grid, fill):
    """Deposit amounts and signatory names stay blank until an enterprise material is cited."""
    if fill.get("material_ids"):
        return False
    label = _row_label(grid, fill["row"], fill["column"]) + "\n" + _column_header(
        grid, fill["row"], fill["column"])
    return bool(_ENTERPRISE_SLOT.search(label))


def _blank_uncited_signatory(block, unit):
    """Drop a name typed after a signature label when the block cites no enterprise material."""
    if block.get("kind") != "paragraph":
        return block, False
    if block.get("material_ids") or unit.get("material_ids"):
        return block, False
    text = block.get("text") or ""

    def replacer(match):
        if match.group(2) in {"姓名", "职务", "签章"}:
            return match.group(0)
        return match.group(1)

    blanked, count = _SIGNATORY_NAME.subn(replacer, text)
    if not count or blanked == text:
        return block, False
    return {**block, "text": blanked}, True


def xml_text(value):
    """Drop characters XML 1.0 cannot store. Frozen source bytes stay unchanged."""
    if not isinstance(value, str):
        return value
    return _XML_ILLEGAL.sub("", value)


def _prepare_document():
    document = Document()
    write = document.add_paragraph

    def add_paragraph(text="", style=None):
        text = xml_text(text) if isinstance(text, str) else text
        return write(text) if style is None else write(text, style=style)

    document.add_paragraph = add_paragraph
    return document
PENDING_ANALYSIS_NOTE = "分析整理（待确认）：摘要及适用范围仍需结合原文和有效补遗核对。"


def _hard_paragraph_break(previous, following):
    """A PDF line wrap is not a new paragraph. A finished sentence, a citation, or a new item is."""
    if following.startswith("《") or re.match(r"^(?:\d+[.、．]|[（(]\d+[）)]|[一二三四五六七八九十]+、)", following):
        return True
    return previous.endswith(("。", "！", "？", "；", "：", ":", "》"))


def _display_line(line):
    return re.sub(r"^( {0,3})#{1,6}[ \t]+", r"\1", line)


def _flow_lines(lines):
    paragraphs, buffer = [], []
    def flush():
        if buffer:
            paragraphs.append("".join(buffer))
            buffer.clear()
    for line in lines:
        visible = line.strip()
        if not visible:
            flush()
            continue
        if buffer and _hard_paragraph_break(buffer[-1].strip(), visible):
            flush()
        buffer.append(line[:len(line) - len(line.lstrip())] + visible)
        if visible.endswith(("。", "！", "？", "；")):
            flush()
    flush()
    return paragraphs


def _paragraphs_from_pieces(pieces):
    """Join adjacent slices of one source range unless the source marks a real paragraph."""
    paragraphs, buffer, previous = [], [], None

    def flush():
        if buffer:
            paragraphs.extend(_flow_lines(buffer))
            buffer.clear()

    for piece in pieces:
        if previous is not None:
            same = previous["range_id"] == piece["range_id"] and piece["start"] >= previous["end"]
            cut = any(offset in previous["breaks"] for offset in range(previous["end"], piece["start"] + 1))
            if not same or cut:
                flush()
        cursor = piece["start"]
        for index, line in enumerate(piece["text"].split("\n")):
            if index:
                if cursor in piece["breaks"]:
                    flush()
                cursor += 1
            cleaned = _display_line(line)
            if cleaned.strip():
                buffer.append(cleaned)
            elif buffer:
                flush()
            cursor += len(line)
        previous = piece
    flush()
    return [item for item in paragraphs if item]


def _template_paragraphs(text, breaks, start=0):
    """A whole form keeps its line breaks. Only a recorded paragraph boundary starts a new paragraph."""
    if not breaks:
        shown = re.sub(r"(?m)^( {0,3})#{1,6}[ \t]+", r"\1", text)
        return [shown] if shown.strip() else []
    chunks, chunk = [], []
    for index, char in enumerate(text):
        if char == "\n" and start + index in breaks:
            chunks.append("".join(chunk))
            chunk = []
        else:
            chunk.append(char)
    chunks.append("".join(chunk))
    shown = []
    for chunk in chunks:
        value = re.sub(r"(?m)^( {0,3})#{1,6}[ \t]+", r"\1", chunk)
        if value.strip():
            shown.append(value)
    return shown


def _display_title(title):
    """Drop a source appendix locator when a business title remains. Do not invent one."""
    match = re.match(r"技术附表[A-Za-z0-9]+\s+(\S.*)", title or "")
    return match.group(1) if match else title


def _source_key(reference):
    return reference["source_index_ref"]["sha256"], reference["unit_id"]


def _requirement_key(reference):
    return json.dumps({key: value for key, value in reference.items() if value is not None},
                      ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def _requirement_value(value, *, parent_label=None):
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        return "\n".join(_requirement_value(item) for item in value)
    if isinstance(value, dict):
        labels = {"value": "数值", "unit": "单位", "quote": "原文", "method": "评分方法",
                  "points": "分值", "max_points": "最高分", "effect": "后果", "trigger": "触发条件",
                  "fields": "填写字段", "documents": "提交材料"}
        values = []
        for index, (field, item) in enumerate(value.items()):
            label = labels.get(field, "待核内容")
            prefix = "" if index == 0 and label == parent_label else f"{label}："
            values.append(prefix + _requirement_value(item))
        return "\n".join(values)
    if isinstance(value, bool):
        return "是" if value else "否"
    return "待核" if value is None else str(value)


def _requirement_text(rule):
    values = [_requirement_value(rule["text"])]
    labels = {"subject": "主体", "scope": "适用范围",
              "conditions": "条件", "exceptions": "例外", "numbers": "量化事实", "scoring": "评分细则",
              "consequence": "后果", "submission": "提交要求"}
    for field, label in labels.items():
        value = rule.get(field)
        if value is None or value == "" or value == [] or value == {}:
            continue
        if ((field in {"subject", "scope"} and not isinstance(value, str))
                or (field in {"conditions", "exceptions"} and (
                    not isinstance(value, list) or any(not isinstance(item, str) for item in value)))
                or (field == "numbers" and not isinstance(value, list))
                or (field in {"scoring", "consequence", "submission"} and not isinstance(value, dict))):
            label += "（待核）"
        values.append(f"{label}：{_requirement_value(value, parent_label=label)}")
    return "\n".join(values)


def _walk(chapters, prefix=()):
    for ordinal, chapter in enumerate(chapters, 1):
        path = (*prefix, ordinal)
        yield chapter, path
        yield from _walk(chapter.get("children", []), path)


def _body_entries(entries):
    notes = [path for chapter, path in entries if chapter.get("presentation_role") == "submission_note"]
    return [(chapter, path) for chapter, path in entries
            if not any(path[:len(parent)] == parent for parent in notes)]


def _carried_source(target):
    """Directory compilation stores verbatim source in purpose. Internal instructions do not."""
    purpose = target.get("purpose") or ""
    if target.get('source_body_contract') == SOURCE_BODY_CONTRACT:
        return purpose
    if target.get("manual_fill") and target.get("support_origins") == ["tender"]:
        return purpose.strip()
    return ""


_SOURCE_NUMBERED = re.compile(
    r"^(?:[一二三四五六七八九十百千]+\s*[、．.]"
    r"|[（(][一二三四五六七八九十百千]+[）)]"
    r"|[0-9０-９]+(?:\s*[-－]\s*[0-9０-９]+)+(?:\s+|$)"
    r"|\d+(?:\.\d+)+\s+"
    r"|第[一二三四五六七八九十百千0-9]+[章节部分编册])"
)
_LEADING_SUB_NUMBER = re.compile(
    r"^(?:"
    r"[（(]\s*[一二三四五六七八九十百千0-9０-９]+\s*[）)]\s*"
    r"|[0-9０-９]+(?:\s*[-－]\s*[0-9０-９]+)+\s*"
    r"|\d+(?:\.\d+)+\s+"
    r"|\d+\s*[.．、]\s*"
    r"|[一二三四五六七八九十百千]+\s*[、．.]\s*"
    r")"
)
_CN_ORDINAL_PREFIX = re.compile(r"^([一二三四五六七八九十百千]+)\s*[、．.]\s*")
_CHAPTER_ORDINAL_PREFIX = re.compile(r"^第([一二三四五六七八九十百千0-9]+)[章节部分编册]\s*")
_ARABIC_L1_PREFIX = re.compile(r"^(\d+)(?:\s*[、．.]\s*|\s+)(?!\d)")
_SUBFORM_OR_MINOR_PREFIX = re.compile(
    r"^(?:[0-9０-９]+(?:\s*[-－]\s*[0-9０-９]+)+(?:\s+|$)"
    r"|[（(][一二三四五六七八九十百千]+[）)]"
    r"|\d+(?:\.\d+)+\s+)"
)
_TRAILING_SUBCODE = re.compile(r"(?:的?格式)?\s*[（(]\s*[0-9０-９]+\s*[A-Za-z]?\s*[）)]\s*$")


def _strip_sub_number(text):
    raw = (text or "").strip()
    stripped = _LEADING_SUB_NUMBER.sub("", raw, count=1).strip()
    return stripped or raw


def _normalize_l1_label(text):
    raw = (text or "").strip()
    if _CN_ORDINAL_PREFIX.match(raw):
        return _CN_ORDINAL_PREFIX.sub(r"\1、", raw, count=1)
    return raw


def _parse_cn_number(text):
    digits = {"零": 0, "一": 1, "二": 2, "三": 3, "四": 4, "五": 5, "六": 6, "七": 7, "八": 8, "九": 9}
    if not text:
        return None
    if text.isdigit():
        return int(text)
    if text == "十":
        return 10
    if "百" in text:
        head, _, tail = text.partition("百")
        hundreds = digits.get(head) if head else 1
        if hundreds is None:
            return None
        if not tail:
            return hundreds * 100
        rest = _parse_cn_number(tail.lstrip("零")) if tail.lstrip("零") else 0
        return None if rest is None else hundreds * 100 + rest
    if "十" in text:
        head, _, tail = text.partition("十")
        tens = digits.get(head) if head else 1
        ones = digits.get(tail) if tail else 0
        if tens is None or ones is None:
            return None
        return tens * 10 + ones
    return digits.get(text)


def _extract_l1_ordinal(title):
    raw = (title or "").strip()
    if match := _CN_ORDINAL_PREFIX.match(raw):
        return _parse_cn_number(match.group(1)), "cn"
    if match := _CHAPTER_ORDINAL_PREFIX.match(raw):
        return _parse_cn_number(match.group(1)), "cn"
    if match := _ARABIC_L1_PREFIX.match(raw):
        return int(match.group(1)), "arabic"
    return None, None


def _compact_heading(text):
    return re.sub(r"\s+", "", text or "")


def _is_duplicate_heading_line(heading_text, first_line):
    h_strip, f_strip = (heading_text or "").strip(), (first_line or "").strip()
    h_compact, f_compact = _compact_heading(h_strip), _compact_heading(f_strip)
    if not h_compact or not f_compact:
        return False
    if f_compact == h_compact:
        return True
    h_core = _compact_heading(_TRAILING_SUBCODE.sub("", _strip_sub_number(h_strip)))
    f_core = _compact_heading(_TRAILING_SUBCODE.sub("", _strip_sub_number(f_strip)))
    if f_core and h_core and f_core == h_core:
        return True
    if len(f_strip) <= 60:
        hm = _CN_ORDINAL_PREFIX.match(h_strip)
        fm = _CN_ORDINAL_PREFIX.match(f_strip)
        if hm and fm and hm.group(1) == fm.group(1):
            return True
    return False


def _write_carried_source(document, target, *, keep_with_next=False, heading_text=None, keep_blank_lines=False):
    text = _carried_source(target)
    if not text.strip():
        return False
    exact = target.get('source_body_contract') == SOURCE_BODY_CONTRACT
    lines = text.split("\n")
    if heading_text and not exact:
        first_nonempty = next((idx for idx, line in enumerate(lines) if line.strip()), None)
        if first_nonempty is not None:
            raw_core = _SOURCE_NUMBERED.sub("", lines[first_nonempty].strip(), count=1)
            if not re.search(r" {3,}|\t", raw_core):
                for span in range(1, min(4, len(lines) - first_nonempty) + 1):
                    joined = "".join(line.strip() for line in lines[first_nonempty:first_nonempty + span])
                    if _is_duplicate_heading_line(heading_text, joined):
                        lines = lines[first_nonempty + span:]
                        break
    wrote = False
    for paragraph in lines:
        if not exact:
            if not paragraph.strip() and not keep_blank_lines:
                continue
            paragraph = re.sub(r' {2,}', lambda match: '\u00a0' * len(match.group()), paragraph)
        added = document.add_paragraph(paragraph)
        if keep_with_next:
            added.paragraph_format.keep_with_next = True
        wrote = True
    return wrote


def _pdf_row_heights(artifacts, source, locator, row_count):
    """Use source rules only when they account for every native grid row."""
    import pypdfium2 as pdfium
    import pypdfium2.raw as raw
    from docreader.parser.pdf_parser import _PDFIUM_LOCK
    from docreader.parser.pdf_tables import _cluster_positions, collect_rule_lines, table_row_rules

    try:
        top, bottom = locator['top'], locator['bottom']
        if row_count == 1:
            return [top - bottom] if top > bottom else None
        data = artifacts.read_bytes(source['original_ref'])
        if not data.startswith(b'%PDF'):
            return None
        with _PDFIUM_LOCK, pdfium.PdfDocument(data) as pdf:
            horizontal, vertical = collect_rule_lines(pdf[locator['page_ordinal']], raw)
        left, right = locator['left'], locator['right']
        candidates = [line for line in horizontal if bottom - 3.5 <= line[1] <= top + 3.5
                      and line[0] <= right and line[2] >= left]
        borders = [line for line in vertical if left - 3.5 <= line[0] <= right + 3.5]
        ruled = table_row_rules(candidates, borders)
        levels = sorted(_cluster_positions([line[1] for line in ruled or candidates], 3.5), reverse=True)
        if not ruled and len(levels) != row_count + 1:
            full = [line for line in candidates if line[2] - line[0] > (right - left) * 0.5]
            levels = sorted(_cluster_positions([line[1] for line in full], 3.5), reverse=True)
        if (len(levels) != row_count + 1 or abs(levels[0] - top) > 3.5
                or abs(levels[-1] - bottom) > 3.5):
            return None
        return [upper - lower for upper, lower in zip(levels, levels[1:])]
    except (OSError, ValueError, KeyError, IndexError, TypeError, pdfium.PdfiumError):
        return None


def _single_cell_centering(artifacts, source, locator):
    """Use original PDF glyph positions to retain a centered single-cell form."""
    import pypdfium2 as pdfium
    import pypdfium2.raw as raw
    from docreader.parser.pdf_parser import _PDFIUM_LOCK, _page_chars

    try:
        data = artifacts.read_bytes(source['original_ref'])
        if not data.startswith(b'%PDF'):
            return False, False
        with _PDFIUM_LOCK, pdfium.PdfDocument(data) as pdf:
            page = pdf[locator['page_ordinal']]
            text = page.get_textpage()
            try:
                chars, _width = _page_chars(text, page, raw)
            finally:
                text.close()
        left, right, top, bottom = (locator[k] for k in ('left', 'right', 'top', 'bottom'))
        chars = [char for char in chars if char['ch'].strip()
                 and left <= (char['x0'] + char['x1']) / 2 <= right
                 and bottom <= (char['y0'] + char['y1']) / 2 <= top]
        if not chars or right <= left or top <= bottom:
            return False, False
        center_x = (min(c['x0'] for c in chars) + max(c['x1'] for c in chars)) / 2
        center_y = (min(c['y0'] for c in chars) + max(c['y1'] for c in chars)) / 2
        return (abs((center_x - left) / (right - left) - 0.5) <= 0.08,
                abs((center_y - bottom) / (top - bottom) - 0.5) <= 0.08)
    except (OSError, ValueError, KeyError, IndexError, pdfium.PdfiumError):
        return False, False


def _pdf_table_typography(artifacts, source, locator, grid, heights, available_width):
    """Recover a uniform source font and measured cell spacing, without changing source text."""
    import pypdfium2 as pdfium
    import pypdfium2.raw as raw
    from docreader.parser.pdf_parser import _PDFIUM_LOCK
    from docreader.parser.pdf_tables import collect_rule_lines
    from docreader.tender.signed_cover_layout import fill_line_parts

    try:
        data = artifacts.read_bytes(source['original_ref'])
        if not data.startswith(b'%PDF') or not heights or not grid.get('widths_mm'):
            return None
        left, right, top, bottom = (locator[key] for key in ('left', 'right', 'top', 'bottom'))
        chars = []
        with _PDFIUM_LOCK, pdfium.PdfDocument(data) as pdf:
            page = pdf[locator['page_ordinal']]
            horizontal, _ = collect_rule_lines(page, raw)
            text = page.get_textpage()
            try:
                matrix = raw.FS_MATRIX()
                for index in range(text.count_chars()):
                    ch = text.get_text_range(index, 1)
                    if not ch.strip():
                        continue
                    x0, y0, x1, y1 = text.get_charbox(index)
                    if left <= (x0 + x1) / 2 <= right and bottom <= (y0 + y1) / 2 <= top:
                        origin_x, origin_y = c_double(), c_double()
                        if (not raw.FPDFText_GetCharOrigin(text, index, byref(origin_x), byref(origin_y))
                                or not raw.FPDFText_GetMatrix(text, index, byref(matrix))):
                            return None
                        # PDFium reports the untransformed size. Map the text's vertical axis to the page.
                        size = round(raw.FPDFText_GetFontSize(text, index) * hypot(matrix.c, matrix.d), 2)
                        if not isfinite(size) or size <= 0:
                            return None
                        chars.append({'text': ch, 'x0': x0, 'x1': x1, 'y0': y0, 'y1': y1,
                                      'baseline': round(origin_y.value, 2), 'font': size})
            finally:
                text.close()
        sizes = {char['font'] for char in chars}
        if len(sizes) != 1:
            return None
        size = next(iter(sizes))
        gap_tolerance = size if right - left > available_width else None
        xs, ys = [left], [top]
        for width in grid['widths_mm']:
            xs.append(xs[-1] + width / sum(grid['widths_mm']) * (right - left))
        for height in heights:
            ys.append(ys[-1] - height)
        gaps, insets, fill_lines = [], [], {}
        for cell in grid['cells']:
            row, column = cell['row'], cell['column']
            x0, x1 = xs[column], xs[column + cell.get('col_span', 1)]
            y1, y0 = ys[row], ys[row + cell.get('row_span', 1)]
            selected = [char for char in chars if x0 <= (char['x0'] + char['x1']) / 2 <= x1
                        and y0 <= (char['y0'] + char['y1']) / 2 <= y1]
            if selected:
                insets.extend([max(0, min(char['x0'] for char in selected) - x0),
                               max(0, x1 - max(char['x1'] for char in selected))])
                baselines = sorted({char['baseline'] for char in selected}, reverse=True)
                gaps.extend(upper - lower for upper, lower in zip(baselines, baselines[1:])
                            if upper - lower >= size * 0.5)
                fixed = cell.get('text') or ''
                if len(baselines) == 1 and fixed and '\n' not in fixed and x1 > x0:
                    rules = [(a, b) for a, y, b in horizontal if b - a >= size / 2
                             and x0 - 1 <= a and b <= x1 + 1 and y0 + 1 < y < y1 - 1
                             and abs(y - baselines[0]) <= size / 4]
                    field = fill_line_parts(selected, fixed, rules, gap_tolerance=gap_tolerance)
                    if field:
                        start, parts = field
                        relative = [part if isinstance(part, str) else ((part[0] - x0) / (x1 - x0), part[1])
                                    for part in parts]
                        fill_lines[row, column] = (fixed, (start - x0) / (x1 - x0), relative)
        return {'font_size': size, 'line_spacing': median(gaps) if gaps else None,
                'padding': min([5.4, *insets]), 'fill_lines': fill_lines}
    except (OSError, ValueError, KeyError, IndexError, TypeError, pdfium.PdfiumError):
        return None


_BORDER_SIDES = ('top', 'left', 'bottom', 'right', 'insideH', 'insideV')


def _pdf_table_borders(artifacts, source, locator) -> dict[str, int] | None:
    """Measure PDF rule stroke/fill thickness in OOXML eighths-of-a-point per table border side."""
    import pypdfium2 as pdfium
    import pypdfium2.raw as raw
    from docreader.parser.pdf_parser import _PDFIUM_LOCK

    try:
        page_ordinal = locator.get('page_ordinal')
        bounds = [locator.get(key) for key in ('left', 'bottom', 'right', 'top')]
        if type(page_ordinal) is not int or any(not isinstance(value, (int, float)) for value in bounds):
            return None
        left, bottom, right, top = bounds
        data = artifacts.read_bytes(source['original_ref'])
        if not data.startswith(b'%PDF'):
            return None
        buckets: dict[str, list[float]] = {side: [] for side in _BORDER_SIDES}
        all_pts: list[float] = []
        with _PDFIUM_LOCK, pdfium.PdfDocument(data) as pdf:
            page = pdf[page_ordinal]
            for obj in page.get_objects():
                if raw.FPDFPageObj_GetType(obj) != raw.FPDF_PAGEOBJ_PATH:
                    continue
                try:
                    ox0, oy0, ox1, oy1 = obj.get_bounds()
                except Exception:
                    continue
                x0, x1 = (ox0, ox1) if ox0 <= ox1 else (ox1, ox0)
                y0, y1 = (oy0, oy1) if oy0 <= oy1 else (oy1, oy0)
                w, h = x1 - x0, y1 - y0
                fill, stroke = c_int(), c_int()
                raw.FPDFPath_GetDrawMode(obj, byref(fill), byref(stroke))
                if not fill.value and not stroke.value:
                    continue
                sw = c_float()
                raw.FPDFPageObj_GetStrokeWidth(obj, byref(sw))
                if w >= 4 and h <= 6.0 and w >= h * 3:
                    y_mid = (y0 + y1) / 2
                    if not (bottom - 3.5 <= y_mid <= top + 3.5 and x1 >= left - 3.5 and x0 <= right + 3.5):
                        continue
                    if stroke.value and not fill.value:
                        pt = float(sw.value)
                    elif fill.value and not stroke.value:
                        pt = float(h)
                    else:
                        pt = float(sw.value) if (sw.value > 0 and h <= 2.2 * sw.value) else float(h)
                    if not 0 < pt <= 4.0:
                        continue
                    all_pts.append(pt)
                    if abs(y_mid - top) <= 3.5:
                        buckets['top'].append(pt)
                    elif abs(y_mid - bottom) <= 3.5:
                        buckets['bottom'].append(pt)
                    elif bottom + 3.5 < y_mid < top - 3.5:
                        buckets['insideH'].append(pt)
                elif h >= 4 and w <= 6.0 and h >= w * 3:
                    x_mid = (x0 + x1) / 2
                    if not (left - 3.5 <= x_mid <= right + 3.5 and y1 >= bottom - 3.5 and y0 <= top + 3.5):
                        continue
                    if stroke.value and not fill.value:
                        pt = float(sw.value)
                    elif fill.value and not stroke.value:
                        pt = float(w)
                    else:
                        pt = float(sw.value) if (sw.value > 0 and w <= 2.2 * sw.value) else float(w)
                    if not 0 < pt <= 4.0:
                        continue
                    all_pts.append(pt)
                    if abs(x_mid - left) <= 3.5:
                        buckets['left'].append(pt)
                    elif abs(x_mid - right) <= 3.5:
                        buckets['right'].append(pt)
                    elif left + 3.5 < x_mid < right - 3.5:
                        buckets['insideV'].append(pt)
        if not all_pts:
            return None
        fallback = float(median(all_pts))
        return {
            side: max(4, min(24, round((float(median(buckets[side])) if buckets[side] else fallback) * 8)))
            for side in _BORDER_SIDES
        }
    except (OSError, ValueError, KeyError, IndexError, TypeError, pdfium.PdfiumError):
        return None


def _apply_table_borders(table, borders: dict[str, int] | None):
    if not borders:
        return
    tbl_pr = table._tbl.tblPr
    existing = tbl_pr.find(qn('w:tblBorders'))
    if existing is not None:
        tbl_pr.remove(existing)
    tbl_borders = OxmlElement('w:tblBorders')
    for side in _BORDER_SIDES:
        if side not in borders:
            continue
        edge = OxmlElement(f'w:{side}')
        edge.set(qn('w:val'), 'single')
        edge.set(qn('w:sz'), str(borders[side]))
        edge.set(qn('w:space'), '0')
        edge.set(qn('w:color'), 'auto')
        tbl_borders.append(edge)
    tbl_look = tbl_pr.find(qn('w:tblLook'))
    if tbl_look is not None:
        tbl_pr.insert(list(tbl_pr).index(tbl_look), tbl_borders)
    else:
        tbl_pr.append(tbl_borders)


def _display_paths(entries):
    paths, identities, counts = {}, {}, defaultdict(int)
    for chapter, path in _body_entries(entries):
        parent = paths.get(path[:-1], ())
        if chapter.get("presentation_role", "body") in {"cover", "content"}:
            paths[path] = parent
            continue
        counts[parent] += 1
        paths[path] = (*parent, counts[parent])
        identities[chapter["chapter_id"]] = paths[path]
    return identities


def _page_width(document):
    section = document.sections[-1]
    return section.page_width - section.left_margin - section.right_margin


def _table_layout(document, table, widths=None, header_count=0):
    # Widths come only from the source grid. Missing widths stay unset.
    if widths:
        available = _page_width(document)
        factor = min(1, available / sum(widths)) if sum(widths) else 1
        widths = [int(width * factor) for width in widths]
        table.autofit = False
        for column, width in zip(table.columns, widths):
            column.width = width
    for number, row in enumerate(table.rows):
        if number < header_count:
            header = OxmlElement("w:tblHeader")
            header.set(qn("w:val"), "true")
            row._tr.get_or_add_trPr().append(header)
        if not widths:
            for cell in row.cells:
                cell.vertical_alignment = WD_CELL_VERTICAL_ALIGNMENT.TOP
            continue
        for cell, width in zip(row.cells, widths):
            cell.width = width
            cell.vertical_alignment = WD_CELL_VERTICAL_ALIGNMENT.TOP
    return widths or []


def _heading_numbering(document, starting_path):
    numbering = document.part.numbering_part.element
    abstract_id = max((int(n.get(qn('w:abstractNumId')))
                       for n in numbering.findall(qn('w:abstractNum'))), default=-1) + 1
    abstract = OxmlElement('w:abstractNum')
    abstract.set(qn('w:abstractNumId'), str(abstract_id))
    kind = OxmlElement('w:multiLevelType')
    kind.set(qn('w:val'), 'multilevel')
    abstract.append(kind)
    for index in range(9):
        level = OxmlElement('w:lvl')
        level.set(qn('w:ilvl'), str(index))
        for tag, value in (('start', '1'), ('numFmt', 'decimal'), ('suff', 'space'),
                           ('lvlText', '.'.join(map(str, starting_path)) if len(starting_path) > 9 and index == 8
                            else '.'.join('%' + str(i + 1) for i in range(index + 1))),
                           ('lvlJc', 'left')):
            element = OxmlElement('w:' + tag)
            element.set(qn('w:val'), value)
            level.append(element)
        abstract.append(level)
    first_num = numbering.find(qn('w:num'))
    if first_num is None:
        numbering.append(abstract)
    else:
        first_num.addprevious(abstract)
    instance = numbering.add_num(abstract_id)
    for index, start in enumerate(starting_path[:9]):
        instance.add_lvlOverride(index).add_startOverride(start)
    return instance.numId


def _cn_ordinal(number):
    digits = "零一二三四五六七八九"
    if number <= 10:
        return "十" if number == 10 else digits[number]
    if number < 20:
        return "十" + digits[number - 10]
    tens, ones = divmod(number, 10)
    return digits[tens] + "十" + (digits[ones] if ones else "")


_CATALOG_LEADER = re.compile(r"[.．…]{3,}|…{2,}")


def _catalog_label(line, mark):
    """The tender catalog entry with normalized delimiter spacing."""
    token = f"{mark}、"
    start = line.find(token)
    if start < 0:
        return None
    rest = line[start:]
    leader = _CATALOG_LEADER.search(rest)
    if leader is None:
        return None
    label = rest[:leader.start()].strip()
    return _normalize_l1_label(label) if label.startswith(token) else None


def _catalog_labels(pages):
    lines = [line for page in pages for line in str(page).splitlines()]
    for index, line in enumerate(lines):
        if "投标文件格式" not in line.replace(" ", "").replace("\u3000", ""):
            continue
        labels, cursor, number = [], index, 1
        while cursor < len(lines) and number <= 40:
            label = _catalog_label(lines[cursor], _cn_ordinal(number))
            if label is None:
                if cursor == index:
                    cursor += 1
                    continue
                break
            labels.append(label)
            number += 1
            cursor += 1
        if len(labels) >= 2 and labels[0].startswith("一、"):
            return labels
    return []


def _literal_pages(artifacts, authoring_input):
    frozen_ref = (authoring_input or {}).get("frozen_ref")
    if not frozen_ref:
        return []
    try:
        frozen = artifacts.read_json(frozen_ref)
    except Exception:
        return []
    if not isinstance(frozen, dict):
        return []
    pages = []
    for document in frozen.get("documents") or []:
        if not isinstance(document, dict):
            continue
        raw_ref = document.get("raw_ref")
        if not raw_ref:
            continue
        try:
            raw = artifacts.read_json(raw_ref)
            literal_ref = raw.get("literal_source_ref") if isinstance(raw, dict) else None
            literal = artifacts.read_json(literal_ref) if literal_ref else None
        except Exception:
            continue
        if not isinstance(literal, dict):
            continue
        for page in literal.get("pages") or []:
            stream = page.get("text_stream") if isinstance(page, dict) else None
            if isinstance(stream, str):
                pages.append(stream)
    return pages


def _source_first_line(chapter):
    for target in chapter.get("targets") or []:
        text = _carried_source(target)
        first = next((line.strip() for line in text.splitlines() if line.strip()), "")
        if first:
            return first
    return ""


def _source_mark(chapter):
    match = re.match(r"([一二三四五六七八九十百千]+)\s*[、．.]", (chapter.get("title") or "").strip())
    if match:
        return match.group(1)
    first = _source_first_line(chapter)
    match = re.match(r"([一二三四五六七八九十百千]+)\s*[、．.]", first)
    return match.group(1) if match else None


def _catalog_rows(entries, labels):
    by_mark = {}
    for chapter, path in entries:
        if len(path) != 1 or chapter.get("presentation_role", "body") in {"cover", "content", "submission_note"}:
            continue
        mark = _source_mark(chapter)
        if mark and mark not in by_mark:
            by_mark[mark] = chapter
    return [(label, by_mark.get(label.split("、", 1)[0])) for label in labels]


def _uses_source_numbering(entries, catalog_titles):
    if catalog_titles:
        return True
    return any(
        len(path) == 1
        and chapter.get("presentation_role", "body") not in {"cover", "content", "submission_note"}
        and bool(_SOURCE_NUMBERED.match((chapter.get("title") or "").strip()))
        for chapter, path in entries
    )


def _build_source_numbering_plan(entries, catalog_rows):
    """Build consistent L1 (tender format) + multi-level Arabic sub-chapter (N.1 / N.1.1) plan."""
    normalized_catalog = [(_normalize_l1_label(label), chapter) for label, chapter in catalog_rows]
    visible_entries = [
        (chapter, path) for chapter, path in entries
        if chapter.get("presentation_role", "body") not in {"cover", "content", "submission_note"}
    ]
    visible_roots = [(chapter, path) for chapter, path in visible_entries if len(path) == 1]
    children_by_path = defaultdict(list)
    for chapter, path in visible_entries:
        if len(path) >= 2:
            children_by_path[path[:-1]].append((chapter, path))

    catalog_index = {
        chapter["chapter_id"]: idx
        for idx, (_label, chapter) in enumerate(normalized_catalog)
        if chapter is not None
    }
    l1_style = "cn" if normalized_catalog else "arabic"
    if not normalized_catalog:
        for chapter, _path in visible_roots:
            _num, style = _extract_l1_ordinal(chapter.get("title") or "")
            if style is not None:
                l1_style = style
                break

    def _is_flat_minor(chapter):
        first_line = _source_first_line(chapter)
        return bool(
            _SUBFORM_OR_MINOR_PREFIX.match(first_line)
            or _SUBFORM_OR_MINOR_PREFIX.match((chapter.get("title") or "").strip())
        )

    last_numbered_root_pos = max(
        (
            idx for idx, (ch, _p) in enumerate(visible_roots)
            if ch["chapter_id"] in catalog_index or _extract_l1_ordinal(ch.get("title") or "")[0] is not None
        ),
        default=-1,
    )

    rendered_titles = {}
    rendered_levels = {}
    toc_listed = []
    # Track child counters per root so sandwiched unnumbered chapters append cleanly after existing children.
    root_child_counts = {}
    current_root_id = None
    current_root_num = 0
    cursor = 0

    def _emit_catalog_before(limit_idx):
        nonlocal cursor, current_root_num
        while cursor < limit_idx:
            c_label, c_chapter = normalized_catalog[cursor]
            c_num, _ = _extract_l1_ordinal(c_label)
            if c_num is not None:
                current_root_num = max(current_root_num, c_num)
            if c_chapter is None:
                toc_listed.append((c_label, None, 1))
            cursor += 1

    def _assign_descendants(parent_path, prefix, level, *, start_index=1):
        idx = start_index
        for child, child_path in children_by_path.get(parent_path, ()):
            num_prefix = f"{prefix}.{idx}"
            label = f"{num_prefix} {_strip_sub_number(_display_title(child['title']))}"
            cid = child["chapter_id"]
            rendered_titles[cid] = label
            rendered_levels[cid] = level
            toc_listed.append((label, child, level))
            _assign_descendants(child_path, num_prefix, level + 1)
            idx += 1
        return idx - 1

    for root_pos, (chapter, path) in enumerate(visible_roots):
        cid = chapter["chapter_id"]
        raw_title = _display_title(chapter["title"])
        if cid in catalog_index:
            target_idx = catalog_index[cid]
            _emit_catalog_before(target_idx)
            c_label, _ = normalized_catalog[target_idx]
            l1_num, _ = _extract_l1_ordinal(c_label)
            if l1_num is None:
                l1_num = current_root_num + 1
            current_root_num = max(current_root_num, l1_num)
            rendered_titles[cid] = c_label
            rendered_levels[cid] = 1
            toc_listed.append((c_label, chapter, 1))
            root_child_counts[cid] = _assign_descendants(path, str(l1_num), 2)
            current_root_id = cid
            cursor = max(cursor, target_idx + 1)
            continue

        if normalized_catalog and _is_flat_minor(chapter):
            rendered_titles[cid] = _normalize_l1_label(raw_title)
            rendered_levels[cid] = 1
            continue

        explicit_num, _ = _extract_l1_ordinal(raw_title)
        if explicit_num is not None:
            l1_label = _normalize_l1_label(raw_title)
            current_root_num = max(current_root_num, explicit_num)
            rendered_titles[cid] = l1_label
            rendered_levels[cid] = 1
            toc_listed.append((l1_label, chapter, 1))
            root_child_counts[cid] = _assign_descendants(path, str(explicit_num), 2)
            current_root_id = cid
            continue

        if current_root_id is not None and root_pos < last_numbered_root_pos:
            next_idx = root_child_counts.get(current_root_id, 0) + 1
            root_child_counts[current_root_id] = next_idx
            num_prefix = f"{current_root_num}.{next_idx}"
            label = f"{num_prefix} {_strip_sub_number(raw_title)}"
            rendered_titles[cid] = label
            rendered_levels[cid] = 2
            toc_listed.append((label, chapter, 2))
            _assign_descendants(path, num_prefix, 3)
            continue

        if normalized_catalog and root_pos > last_numbered_root_pos:
            _emit_catalog_before(len(normalized_catalog))
        l1_num = current_root_num + 1
        current_root_num = l1_num
        clean = _strip_sub_number(raw_title)
        l1_label = f"{_cn_ordinal(l1_num)}、{clean}" if l1_style == "cn" else f"{l1_num} {clean}"
        rendered_titles[cid] = l1_label
        rendered_levels[cid] = 1
        toc_listed.append((l1_label, chapter, 1))
        root_child_counts[cid] = _assign_descendants(path, str(l1_num), 2)
        current_root_id = cid

    if normalized_catalog:
        _emit_catalog_before(len(normalized_catalog))
    return rendered_titles, rendered_levels, toc_listed


def _toc(document, entries, display_paths, toc_listed=None):
    document.add_paragraph("目录", style="Title")
    paragraph = document.add_paragraph()
    for kind in ("begin", "instruction", "separate", "end"):
        element = OxmlElement("w:instrText" if kind == "instruction" else "w:fldChar")
        if kind == "instruction":
            element.set(qn("xml:space"), "preserve")
            element.text = ' TOC \\o "1-9" \\h \\z \\u '
        else:
            element.set(qn("w:fldCharType"), kind)
            if kind == "begin":
                element.set(qn("w:dirty"), "true")
        paragraph.add_run()._r.append(element)
        if kind == "separate":
            first = True
            if toc_listed is not None:
                listed = toc_listed
            else:
                listed = []
                for chapter, path in entries:
                    if chapter.get('presentation_role', 'body') in {'cover', 'content', 'submission_note'}:
                        continue
                    number = '.'.join(map(str, display_paths[chapter['chapter_id']]))
                    listed.append((number + ' ' + _display_title(chapter['title']), chapter, len(path)))
            for label, chapter, level in listed:
                entry = paragraph if first else document.add_paragraph()
                first = False
                entry.paragraph_format.left_indent = Mm(4 * max(0, level - 1))
                run, text = OxmlElement('w:r'), OxmlElement('w:t')
                text.text = xml_text(label)
                if chapter is None:
                    run.append(text)
                    entry._p.append(run)
                    paragraph = entry
                    continue
                link = OxmlElement('w:hyperlink')
                link.set(qn('w:anchor'), bookmark_name(chapter['chapter_id']))
                link.set(qn('w:history'), '1')
                run.append(text)
                link.append(run)
                entry._p.append(link)
                entry.paragraph_format.tab_stops.add_tab_stop(
                    _page_width(document), WD_TAB_ALIGNMENT.RIGHT, WD_TAB_LEADER.DOTS)
                entry.add_run('\t')
                field = OxmlElement('w:fldSimple')
                field.set(qn('w:instr'), f'PAGEREF {bookmark_name(chapter["chapter_id"])} \\h')
                field.set(qn('w:dirty'), 'true')
                result, value = OxmlElement('w:r'), OxmlElement('w:t')
                value.text = '待计算'
                result.append(value)
                field.append(result)
                entry._p.append(field)
                paragraph = entry
    settings = document.settings.element
    update = settings.find(qn("w:updateFields"))
    if update is None:
        update = OxmlElement("w:updateFields")
        settings.append(update)
    update.set(qn("w:val"), "true")


def _submission_notes(outline, requirements, gaps, artifacts, ledger):
    entries = list(_walk(outline.get("chapters", [])))
    rules = {_requirement_key(row["rule_ref"]): row for row in (requirements or {}).get("rules", [])}
    assigned = set()
    target_rules = defaultdict(list)
    for entry in ledger:
        ref = entry["rule_ref"]
        if ref is None or entry["resolution"] == "pending":
            continue
        assigned.add(_requirement_key(ref))
        if entry["target_id"] is not None:
            target_rules[entry["target_id"]].append(ref)
    constraints = outline.get("constraint_rule_refs", [])
    lines = ["# 提交要求与待办", "", "以下内容来自本次固定分析和编制结果，供人工整理提交；不表示已完成履约或企业应答。", ""]
    if requirements is not None and not requirements.get("authoring_input", {}).get("confirmation_ref"):
        lines.extend([PENDING_ANALYSIS_NOTE, ""])

    def append_rules(title, references):
        lines.extend(["## " + title, ""])
        references = {_requirement_key(ref): ref for ref in references}
        for number, reference in enumerate(references.values(), 1):
            rule = rules.get(_requirement_key(reference), {}).get("rule")
            if not isinstance(rule, dict) or not rule.get("text"):
                lines.extend([f"{number}. 具体要求待核对，正式引用保留在大纲和要求底稿中。", ""])
                continue
            lines.extend([f"{number}. " + _requirement_text(rule).replace("\n", "\n   "), ""])
            evidence = rule.get("evidence") or []
            if not isinstance(evidence, list):
                evidence = [evidence]
            for item in evidence:
                quote = _requirement_value(item.get("quote", item) if isinstance(item, dict) else item)
                lines.extend(["> " + quote.replace("\n", "\n> "), ""])

    append_rules("已知提交与编制约束", constraints)
    body_paths = {path for _, path in _body_entries(entries)}
    excerpt_repository = EvidenceRepository(artifacts) if artifacts is not None else None
    for chapter, path in entries:
        if path not in body_paths:
            lines.extend(["## 提交待办：" + chapter["title"], ""])
            for target in chapter.get("targets", []):
                lines.extend(["- " + target["purpose"], ""])
                if artifacts is not None:
                    from docreader.tender.authoring_excerpts import load_source_excerpt, whole_source_excerpts
                    excerpts = list(target.get("source_excerpts", []))
                    precise = {_source_key(ref["source_ref"]) for ref in excerpts}
                    try:
                        for reference in target.get("source_refs", []):
                            if _source_key(reference) not in precise:
                                excerpts.extend(whole_source_excerpts(artifacts, reference, repository=excerpt_repository))
                        for excerpt in excerpts:
                            text = load_source_excerpt(artifacts, excerpt, repository=excerpt_repository)["text"]
                            lines.extend(["> " + text.replace("\n", "\n> "), ""])
                    except (OSError, ValueError, KeyError):
                        lines.extend(["原文暂不可读，来源引用保留在本次大纲中，待人工核对。", ""])
    paths = _display_paths(entries)
    source_labels = {}
    if (artifacts is not None and outline.get('authoring_input', {}).get('frozen_ref')
            and any(target.get('response_form_pending') for chapter, _ in entries for target in chapter.get('targets', []))):
        try:
            frozen = artifacts.read_json(outline['authoring_input']['frozen_ref'])
            source_labels = {record['document_id']: record.get('file_name') or f'已登记来源{number}'
                             for number, record in enumerate(frozen['documents'], 1)}
        except (OSError, ValueError, KeyError):
            pass
    for chapter, _ in entries:
        for target in chapter.get('targets', []):
            pending = target.get('response_form_pending')
            if not pending:
                continue
            lines.extend(['## 原式逐条展开待核：' + chapter['title'], '',
                          '原表保留，来源条款尚未完整展开；须对照以下已绑定来源核定，不能据此认定已逐条响应。', ''])
            for key, label in [('mandate_windows', '原式展开依据'), ('source_windows', '完整条款来源范围')]:
                for window in pending[key]:
                    name = source_labels.setdefault(window['document_id'], f'已登记来源{len(source_labels) + 1}')
                    lines.extend([f"- {label}：《{name}》物理第{window['page'] + 1}页，第{window['start_line'] + 1}–{window['end_line'] + 1}行。", ''])
    if artifacts is not None:
        from docreader.tender.authoring_excerpts import source_excerpts_text
        for chapter, _ in entries:
            for target in chapter.get('targets', []):
                guidance = (target.get('response_table') or {}).get('source_guidance', [])
                if not guidance:
                    continue
                lines.extend(['## 编制参考：' + chapter['title'], '',
                              '以下为招标原文中的规则或程序参考；主体与触发条件依原文，不表示投标人已履行或已经满足。', ''])
                for entry in guidance:
                    label = '评审规则参考' if entry['kind'] == 'reference' else '评审程序参考（主体依原文）'
                    lines.extend(['### ' + label, ''])
                    try:
                        text = source_excerpts_text(artifacts, entry['source_excerpts'],
                                                    source_join=entry.get('source_join', 'paragraphs'),
                                                    repository=excerpt_repository)
                    except (OSError, ValueError, KeyError):
                        lines.extend(['原文暂不可读，精确来源引用保留在本次编制计划，须核对后使用。', ''])
                    else:
                        lines.extend(['> ' + text.replace('\n', '\n> '), ''])
    for chapter, _ in entries:
        references = [ref for target in chapter.get("targets", []) for ref in target_rules[target["target_id"]]]
        if references:
            location = " ".join(part for part in (
                ".".join(map(str, paths.get(chapter["chapter_id"], ()))), chapter["title"]) if part)
            label = "封面填写要求：" if chapter.get("presentation_role", "body") == "cover" else "章节要求："
            append_rules(label + location, references)
    for issue in outline.get("issues", []):
        if issue["code"] in {"outline_target_excluded", "outline_rule_excluded"}:
            excluded_target = issue["code"] == "outline_target_excluded"
            append_rules("已排除候选及关联要求" if excluded_target else "已明确排除的要求",
                         issue.get("rule_refs", []))
            if excluded_target:
                lines.extend(["此记录仅排除该候选；关联要求在其他响应位置的安排仍保留。", ""])
            if issue.get("detail"):
                lines.extend(["排除理由：" + issue["detail"], ""])
    append_rules("尚未安排的要求", [row["rule_ref"] for key, row in rules.items() if key not in assigned])
    decisions = pending_outline_issues(outline)
    displayed_decisions = {(issue["code"], issue["detail"]) for issue in decisions}
    if decisions:
        lines.extend(["## 适用性与来源待核", "", "由投标编制人员结合原件、企业身份及招标澄清核定，未核定前不视为已满足。", ""])
        for issue in decisions:
            lines.extend([issue["detail"], "", "处理结果：________（人工核定）", ""])
    groups = (
        ('outline_directory_procedure_requirement', '外部程序待执行', True),
        ('outline_directory_requirement_not_applicable', '本次不适用依据', False),
        ('outline_directory_conditional_requirement', '按企业身份或选项填写', True),
        ('outline_directory_source_decision', '来源核定记录', False),
        ('outline_directory_response_form_decision', '原式展开依据核定', False),
        ('outline_directory_response_form_row_roles', '原式行责任核定', False),
        ('outline_directory_title_mapping', '章节名称与来源对应', False),
    )
    separate = {'outline_directory_attachment_unconfirmed', 'outline_directory_image_unconfirmed',
                *(code for code, _, _ in groups)}
    for code, title, checkbox in groups:
        selected = [issue for issue in outline.get('issues', []) if issue.get('code') == code]
        if selected:
            lines.extend(['## ' + title, ''])
            for issue in selected:
                detail = issue['detail']
                lines.extend([('- [ ] ' if checkbox else '') + detail, ''])
    directory_issues = [issue for issue in outline.get("issues", [])
                        if str(issue.get("code", "")).startswith("outline_directory_")
                        and issue.get('code') not in separate
                        and (issue.get('code'), issue.get('detail')) not in displayed_decisions]
    if directory_issues:
        lines.extend(["## 目录待确认", ""])
        for issue in directory_issues:
            detail = (issue.get("detail") or issue.get("code") or "").replace("\n", "\n  ")
            lines.extend(["- " + detail, ""])
    lines.extend(["## 人工填写位置", ""])
    for chapter, _ in entries:
        for target in chapter.get("targets", []):
            if target.get("manual_fill"):
                lines.extend([f"- {chapter['title']}：{target['purpose']}", ""])
    lines.extend(["## 当前核对意见与待办", "", "各项保持原核对含义；不统一视为资料缺失，也不阻止草稿导出。", ""])
    for issue in gaps:
        if (issue.get("code"), issue["detail"]) in displayed_decisions:
            continue
        lines.extend(["- " + issue["detail"].replace("\n", "\n  "), ""])
    return "\n".join(lines)


def _image(document, content):
    """Fit real pixels into the page without cropping or changing their aspect ratio."""
    with Image.open(BytesIO(content)) as original:
        oriented = ImageOps.exif_transpose(original)
        try:
            output = BytesIO()
            oriented.save(output, format="PNG")
            section = document.sections[-1]
            width = section.page_width - section.left_margin - section.right_margin
            height = section.page_height - section.top_margin - section.bottom_margin - Mm(20)
            ratio = min(width / oriented.width, height / oriented.height)
            document.add_picture(BytesIO(output.getvalue()),
                                 width=int(oriented.width * ratio), height=int(oriented.height * ratio))
        finally:
            oriented.close()


def _pdf(document, path):
    import pypdfium2 as pdfium
    from docreader.parser.pdf_parser import _PDFIUM_LOCK, _render_page_to_jpeg

    # PDFium is process-global; use the same lock as ingest/source-view rendering.
    with _PDFIUM_LOCK, pdfium.PdfDocument(str(path)) as original:
        if not len(original):
            raise ValueError("attachment PDF has no pages")
        for ordinal in range(len(original)):
            page = original[ordinal]
            try:
                encoded = _render_page_to_jpeg(page, 150 / 72, 90, 2400)
            finally:
                page.close()
            _image(document, encoded)


def _block(document, block, *, width_ratios=None):
    if block.get("text"):
        document.add_paragraph(block["text"])
    rows = ([block["headers"]] if block.get("headers") else []) + block.get("rows", [])
    if not rows or not any(rows):
        return
    table = document.add_table(rows=len(rows), cols=max(map(len, rows)))
    table.style = "Table Grid"
    widths = ([_page_width(document) * ratio / sum(width_ratios) for ratio in width_ratios]
              if width_ratios else None)
    _table_layout(document, table, widths, 1 if block.get("headers") else 0)
    for row_index, values in enumerate(rows):
        for column_index, text in enumerate(values):
            table.cell(row_index, column_index).text = xml_text(text)


class _Assembler:
    def __init__(self, artifacts, writing_units, review_issues, entries=(), *, render_pdf=None, authoring_input=None):
        self.artifacts = artifacts
        self.authoring_input = authoring_input
        self.render_pdf, self.layout_reports = render_pdf, []
        body_targets = {target['target_id'] for chapter, _ in _body_entries(entries)
                        for target in chapter.get('targets', [])}
        self.note_targets = {target['target_id'] for chapter, _ in entries
                             for target in chapter.get('targets', [])} - body_targets
        self.units = defaultdict(list)
        for unit in writing_units:
            if unit.get('target_ids') and set(unit['target_ids']).issubset(self.note_targets):
                continue
            self.units[unit["chapter_id"]].append(unit)
        self.gaps = list(review_issues or [])
        self.pending_rules = []
        self.unplaced_targets = []
        self.pending_reviews = []
        self._running_headers = {}
        self._response_context = None
        self.attachments = {}
        self.template_parts = {}
        self.repository = EvidenceRepository(artifacts)
        self.display_paths = _display_paths(entries)
        self.catalog_titles = {}
        self.rendered_levels = {}
        self.locations = {target["target_id"]: chapter["title"]
            for chapter, _ in _body_entries(entries) for target in chapter.get("targets", [])}

    def _running_header(self, source_ref, unit):
        text = (unit.get("text") or "").strip()
        locator = unit.get("physical_locator") or unit.get("locator") or {}
        if not text or locator.get("page_ordinal") is None:
            return False
        index_ref = source_ref["source_index_ref"]
        digest = index_ref["sha256"]
        if digest not in self._running_headers:
            raw = self.repository.source_index(index_ref).raw
            metadata = raw.get("metadata", {})
            repeated = {line for field in ("evidence_issues", "presentation_evidence_issues")
                        for issue in metadata.get(field, []) if issue.get("code") == "pdf_repeating_edge_lines_removed"
                        for line in issue.get("lines", [])}
            page_edges = {}
            if repeated:
                for candidate in raw["units"]:
                    locator = candidate.get("physical_locator") or candidate["locator"]
                    page = locator.get("page_ordinal")
                    value = (candidate.get("text") or "").strip()
                    if page is not None and (value or candidate.get("grid")):
                        edge = (candidate["unit_id"], value)
                        page_edges.setdefault(page, [edge, edge])[1] = edge
            self._running_headers[digest] = {unit_id: value for edges in page_edges.values()
                                             for unit_id, value in edges if value in repeated}
        return self._running_headers[digest].get(source_ref["unit_id"]) == text

    def _selected_grid(self, excerpt, loaded):
        ranges = [item for item in loaded.get("ranges") or [] if item.get("row_start") is not None]
        if not ranges:
            return None
        try:
            index = self.repository.source_index(excerpt["source_ref"]["source_index_ref"])
        except (OSError, ValueError, KeyError, TypeError):
            return None
        unit = next((item for item in index.raw["units"]
                     if item["unit_id"] == excerpt["source_ref"]["unit_id"] and item.get("grid")), None)
        if unit is None:
            return None
        return unit["grid"], {item["row_start"] for item in ranges}

    def _grid_rows(self, grid, selected):
        if not selected:
            return None
        chosen = set(selected)
        if 0 not in chosen and any(row > 0 for row in chosen):
            chosen.add(0)
        order = [row for row in range(grid["row_count"]) if row in chosen]
        remap = {row: index for index, row in enumerate(order)}
        cells = []
        for cell in grid["cells"]:
            start = cell["row"]
            if start not in remap:
                continue
            covered = [remap[start + offset] for offset in range(cell.get("row_span", 1)) if start + offset in remap]
            if not covered:
                continue
            cells.append({**cell, "row": remap[start], "row_span": max(covered) - min(covered) + 1})
        return {"row_count": len(order), "column_count": grid["column_count"],
                "cells": cells, **({"widths_mm": grid["widths_mm"]} if grid.get("widths_mm") else {})}

    def _source_index(self, source_ref):
        try:
            return self.repository.source_index(source_ref["source_index_ref"])
        except (OSError, ValueError, KeyError, TypeError):
            return None

    def _prose_pieces(self, excerpt, loaded):
        index = self._source_index(excerpt["source_ref"])
        pieces = []
        for item in loaded.get("ranges") or []:
            source_id = item.get("source_range_id") or item.get("range_id")
            base = index.by_id.get(source_id) if index is not None else None
            pieces.append({"range_id": source_id, "start": item.get("start", 0), "end": item.get("end", 0),
                           "text": item.get("text") or "", "breaks": set((base or {}).get("paragraph_breaks") or [])})
        if not pieces and loaded.get("text"):
            pieces.append({"range_id": None, "start": 0, "end": len(loaded["text"]),
                           "text": loaded["text"], "breaks": set()})
        return pieces

    def _template_breaks(self, part, unit):
        # Selector text is already joined for display. Offsets belong to the frozen range, not that join.
        if part.get("selectors") or not unit.get("unit_id"):
            return set(), 0
        index = self._source_index(part["source_ref"])
        text = unit.get("text") or ""
        matched = next((row for row in (index.ranges if index is not None else [])
                        if row.get("unit_id") == unit.get("unit_id") and row.get("row_start") is None
                        and row.get("text") == text), None)
        if matched is None:
            return set(), 0
        return set(matched.get("paragraph_breaks") or []), matched.get("start", 0)

    def _write_prose(self, document, pieces):
        written = False
        for paragraph in _paragraphs_from_pieces(pieces):
            document.add_paragraph(paragraph)
            written = True
        return written

    def _show_bound_requirements(self, document, target, chapter_id):
        from docreader.tender.authoring_excerpts import load_source_excerpt
        if (target.get('source_body_contract') == SOURCE_BODY_CONTRACT or target.get("template_refs") or (target.get("response_table") or {}).get("rows")
                or not target.get("source_excerpts") or not target.get("rule_refs")):
            return False
        shown = False
        pending = None
        prose = []
        def flush_prose():
            nonlocal shown
            if prose and self._write_prose(document, prose):
                shown = True
            prose.clear()
        def flush():
            nonlocal pending, shown
            if pending is None:
                return
            grid, rows, _key = pending
            table = self._grid_rows(grid, rows)
            if table is not None:
                self.table(document, table, [], chapter_id, target["target_id"])
                shown = True
            pending = None
        for excerpt in target["source_excerpts"]:
            try:
                loaded = load_source_excerpt(self.artifacts, excerpt, repository=self.repository)
            except (OSError, ValueError, KeyError):
                flush()
                flush_prose()
                continue
            selected = self._selected_grid(excerpt, loaded)
            if selected is not None:
                flush_prose()
                grid, rows = selected
                key = excerpt["source_ref"]["unit_id"]
                if pending is not None and pending[2] == key:
                    pending[1].update(rows)
                else:
                    flush()
                    pending = [grid, set(rows), key]
                continue
            flush()
            prose.extend(self._prose_pieces(excerpt, loaded))
        flush()
        flush_prose()
        if not shown:
            return False
        self.gap("export_bound_requirement_answer_blank", "已展示绑定的招标要求，企业应答留空。", chapter_id, target["target_id"])
        return True

    def source_context(self, document, target):
        from docreader.tender.source_body import load_source_context
        if not (target.get('source_context_excerpts') or target.get('project_context_excerpts')):
            return
        text = load_source_context(self.artifacts, self.authoring_input, target, repository=self.repository)
        if text.strip():
            document.add_paragraph('原文上下文（非企业应答）：', style='Caption')
            document.add_paragraph(text)

    def gap(self, code, detail, chapter_id, target_id=None):
        value = {"code": code, "detail": detail, "chapter_id": chapter_id}
        if target_id is not None:
            value["target_id"] = target_id
        self.gaps.append(value)

    def load_template(self, part):
        key = template_part_key(part)
        if key not in self.template_parts:
            self.template_parts[key] = load_template_part(self.artifacts, part, repository=self.repository)
        return self.template_parts[key]

    def template(self, document, part, fills, chapter_id, target_id, *, heading=None):
        try:
            loaded = self.load_template(part)
            unit = loaded["unit"]
            grid = unit.get("grid")
            if not grid and self._running_header(part["source_ref"], unit):
                self.gap("export_running_header_omitted", "已省略冻结解析标记的重复页边文字。", chapter_id, target_id)
                return
            if unit.get("text") and not grid:
                # Keep a whole form's own line breaks. Split only where the source recorded a paragraph.
                breaks, start = self._template_breaks(part, unit)
                for paragraph in _template_paragraphs(unit["text"], breaks, start):
                    document.add_paragraph(paragraph)
            if grid:
                if document.paragraphs:
                    document.paragraphs[-1].paragraph_format.keep_with_next = True
                count = part.get("header_row_count")
                if count is None:
                    count = _native_header_count(unit)
                if count is None:
                    count = 0
                locator = unit.get('locator') or {}
                heights = None
                if locator.get('locator_kind') == 'page_table':
                    heights = _pdf_row_heights(self.artifacts, loaded['document'], locator, grid['row_count'])
                centered = (False, False)
                if heights is not None and grid['row_count'] == 1 and grid['column_count'] == 1:
                    centered = _single_cell_centering(self.artifacts, loaded['document'], locator)
                available_width = _page_width(document) / 12700
                typography = (_pdf_table_typography(self.artifacts, loaded['document'], locator, grid, heights,
                                                    available_width)
                              if locator.get('locator_kind') == 'page_table' else None)
                if (heading is not None and heights and typography and typography.get('fill_lines')
                        and locator['right'] - locator['left'] > available_width):
                    section = document.sections[-1]
                    available_height = (section.page_height - section.top_margin - section.bottom_margin) / 12700
                    if sum(heights) < available_height:
                        heading.get_or_add_pPr().get_or_add_pageBreakBefore().val = True
                borders = (_pdf_table_borders(self.artifacts, loaded['document'], locator)
                           if locator.get('locator_kind') == 'page_table' else None)
                self.table(document, grid, fills, chapter_id, target_id, header_count=count,
                           row_heights=heights, centered=centered, typography=typography, borders=borders)
            elif loaded.get("image_ref"):
                _image(document, self.artifacts.read_bytes(loaded["image_ref"]))
                self.gap("export_template_not_editable", "该原格式以真实图片保留，填写位置仍待补。",
                         chapter_id, target_id)
            elif loaded.get("spreadsheet_cells") or unit.get("locator", {}).get("cells"):
                cells = list(loaded.get("spreadsheet_cells", {}).values()) or unit["locator"]["cells"]
                rows = defaultdict(dict)
                for cell in cells:
                    rows[cell["row"]][cell["column"]] = cell.get("text", "")
                columns = sorted({cell["column"] for cell in cells})
                _block(document, {"kind": "table", "rows": [
                    [rows[row].get(column, "") for column in columns] for row in sorted(rows)]})
                self.gap("export_template_structure_incomplete", "仅恢复已有原生单元格，需核对原表合并及填写位置。",
                         chapter_id, target_id)
            elif not unit.get("text"):
                document.add_paragraph("（原格式待补）")
                self.gap("export_template_unrendered", "原格式缺少可渲染的文字、网格或图片。", chapter_id, target_id)
            if fills and not grid:
                self.gap("export_cell_fill_unplaced", "该来源没有可填写的原生网格，填充值未写入原格式。",
                         chapter_id, target_id)
            self.gap("export_template_layout_unverified", "已保留可读取的原文和网格；字体、分页和原版式仍需核对。",
                     chapter_id, target_id)
        except Exception as exc:
            document.add_paragraph("（原格式待补）")
            self.gap("export_source_unavailable", f"原格式暂不可用：{type(exc).__name__}。", chapter_id, target_id)

    def table(self, document, grid, fills, chapter_id, target_id, *, header_count=0, row_heights=None,
              centered=(False, False), typography=None, borders=None, source_rows=None):
        table = document.add_table(rows=grid["row_count"], cols=grid["column_count"])
        table.style = "Table Grid"
        _apply_table_borders(table, borders)
        keep_rows = max(1, header_count)
        if row_heights is not None and len(row_heights) == grid['row_count']:
            section = document.sections[-1]
            available = (section.page_height - section.top_margin - section.bottom_margin) / 12700
            for row, height in zip(table.rows, row_heights):
                row.height = Pt(min(height, available))
                row.height_rule = WD_ROW_HEIGHT_RULE.AT_LEAST
            if source_rows is None and typography and typography.get('fill_lines') and sum(row_heights) < available:
                keep_rows = max(keep_rows, grid['row_count'] - 1)
        supplied = [Mm(width) for width in grid.get("widths_mm") or []]
        widths = _table_layout(document, table, supplied or None, header_count)
        source_width = sum(supplied)
        width_scale = min(1, _page_width(document) / source_width) if source_width else 1
        choices = defaultdict(set)
        for fill in fills:
            if _unsupported_enterprise_slot(grid, fill):
                self.gap("export_enterprise_fact_pending",
                         "保证金金额或签署人没有企业资料，单元格留空待补。",
                         chapter_id, target_id)
                continue
            choices[(fill["row"], fill["column"])].add(fill["text"])
        anchors = {(cell["row"], cell["column"]) for cell in grid["cells"]}
        for position in choices.keys() - anchors:
            self.gap("export_cell_fill_unplaced", f"填充值不对应原网格锚点：{position}。", chapter_id, target_id)
        for cell in grid["cells"]:
            row, column = cell["row"], cell["column"]
            target = table.cell(row, column)
            row_span, col_span = cell.get("row_span", 1), cell.get("col_span", 1)
            if row_span > 1 or col_span > 1:
                target = target.merge(table.cell(row + row_span - 1, column + col_span - 1))
            if widths:
                target.width = sum(widths[column:column + col_span])
            text = cell.get("text", "")
            values = choices.get((row, column), set())
            if text.strip():
                if values - {text}:
                    self.gap("export_fixed_cell_preserved", f"原固定文字已保留，未覆盖单元格({row}, {column})。",
                             chapter_id, target_id)
            elif len(values) > 1:
                self.gap("export_conflicting_cell_fills", f"单元格({row}, {column})有冲突填值，保留原空白。",
                         chapter_id, target_id)
            elif values:
                text = next(iter(values))
            target.text = xml_text(text)
            if typography:
                source_row = source_rows[row] if source_rows is not None else row
                field = typography.get('fill_lines', {}).get((source_row, column))
                font_size = typography['font_size']
                left_padding = typography['padding']
                if field and widths and field[0] == text:
                    paragraph = target.paragraphs[0]
                    paragraph.clear()
                    fmt = paragraph.paragraph_format
                    width = sum(widths[column:column + col_span]) / 12700
                    if width_scale < 1:
                        font_size = max(1, font_size * width_scale)
                        left_padding = min(left_padding, field[1] * width)
                    fmt.left_indent = Pt(max(0, field[1] * width - left_padding))
                    for part in field[2]:
                        if isinstance(part, str):
                            paragraph.add_run(xml_text(part))
                        else:
                            position, underline = part
                            fmt.tab_stops.add_tab_stop(Pt(max(0, position * width - left_padding)))
                            paragraph.add_run('\t').underline = underline
                margins = OxmlElement('w:tcMar')
                for side, padding in (('left', left_padding), ('right', typography['padding'])):
                    margin = OxmlElement('w:' + side)
                    margin.set(qn('w:type'), 'dxa')
                    margin.set(qn('w:w'), str(Pt(padding).twips))
                    margins.append(margin)
                target._tc.get_or_add_tcPr().append(margins)
                measured_spacing = typography['line_spacing']
                for paragraph in target.paragraphs:
                    formatting = paragraph.paragraph_format
                    formatting.space_before = formatting.space_after = Pt(0)
                    if measured_spacing is None:
                        formatting.line_spacing = Pt(typography['font_size'])
                        formatting.line_spacing_rule = WD_LINE_SPACING.AT_LEAST
                    else:
                        formatting.line_spacing = Pt(measured_spacing)
                    snap = OxmlElement('w:snapToGrid')
                    snap.set(qn('w:val'), '0')
                    paragraph._p.get_or_add_pPr().append(snap)
                    for run in paragraph.runs:
                        run.font.size = Pt(font_size)
            if centered[0]:
                target.paragraphs[0].alignment = WD_ALIGN_PARAGRAPH.CENTER
            if centered[1]:
                target.vertical_alignment = WD_CELL_VERTICAL_ALIGNMENT.CENTER
        if len(table.rows) > 1:
            for row in table.rows[:keep_rows]:
                for cell in row.cells:
                    for paragraph in cell.paragraphs:
                        paragraph.paragraph_format.keep_with_next = True
        if not grid.get("widths_mm"):
            for element in list(table._tbl.findall('.//' + qn('w:tcW'))):
                parent = element.getparent()
                if parent is not None:
                    parent.remove(element)
            for element in table._tbl.findall('.//' + qn('w:gridCol')):
                element.attrib.pop(qn('w:w'), None)

    def _native_row(self, excerpt, loaded):
        selected = self._selected_grid(excerpt, loaded)
        if not selected:
            return None
        grid, rows = selected
        if len(rows) != 1:
            return None
        row = next(iter(rows))
        width = grid["column_count"]
        values = [""] * width
        for cell in grid["cells"]:
            if cell["row"] == row and cell["column"] < width:
                values[cell["column"]] = cell.get("text") or ""
        return {"unit_id": excerpt["source_ref"]["unit_id"], "row": row, "values": values, "grid": grid,
                "text": "\n".join(value for value in values if value.strip())}

    def _describe_excerpt(self, excerpt):
        from docreader.tender.authoring_excerpts import load_source_excerpt
        try:
            loaded = load_source_excerpt(self.artifacts, excerpt, repository=self.repository)
        except (OSError, ValueError, KeyError):
            return {"kind": "prose", "text": "（原文要求待核对，来源引用已保留）", "missing": True}
        native = self._native_row(excerpt, loaded)
        if native:
            return {"kind": "grid", **native}
        return {"kind": "prose", "text": re.sub(r"(?m)^( {0,3})#{1,6}[ \t]+", r"\1", loaded["text"])}

    def _row_answer(self, choices, row_id, chapter_id, target_id):
        values = choices.get(row_id, set())
        if len(values) > 1:
            self.gap("export_conflicting_row_fills", "该要求行存在冲突应答，保留完整要求及空白响应。",
                     chapter_id, target_id)
            return ""
        return next(iter(values), "")

    def _response_choices(self, target, units, chapter_id):
        choices = defaultdict(set)
        row_ids = {row["row_id"] for row in target.get("response_table", {}).get("rows", [])}
        for unit in units:
            for fill in unit.get("row_fills", []):
                if fill["row_id"] not in row_ids:
                    continue
                if target.get("manual_fill", False):
                    self.gap("export_manual_content_omitted", "人工填写响应表未采用自动填值。",
                             chapter_id, target["target_id"])
                elif fill.get("text", "").strip() and not fill.get("material_ids"):
                    self.gap("export_row_fill_unsupported", "该行应答没有知识依据，保留要求和空白响应。",
                             chapter_id, target["target_id"])
                else:
                    choices[fill["row_id"]].add(fill["text"])
        return choices

    def _prepare_native_response(self, target, parts, chapter_id):
        from docreader.tender.native_response_table import NativeResponseTableRejected, prepare_native_response_table

        try:
            return prepare_native_response_table(self.artifacts, target, parts, repository=self.repository)
        except NativeResponseTableRejected as error:
            detail = str(error)
        except (OSError, ValueError, KeyError, TypeError):
            detail = "来源或布局合同未能验证。"
        self.gap("export_native_response_table_unconfirmed",
                 "原式逐条展开待核：" + detail + "已保留原表及空位，请核定来源布局后重新展开。",
                 chapter_id, target["target_id"])
        return None

    def native_response_table(self, document, target, units, chapter_id, plan):
        part, loaded = plan['part'], plan['loaded']
        original = loaded['unit']['grid']
        locator = loaded['unit'].get('locator') or {}
        heights = (_pdf_row_heights(self.artifacts, loaded['document'], locator, original['row_count'])
                   if locator.get('locator_kind') == 'page_table' else None)
        typography = (_pdf_table_typography(self.artifacts, loaded['document'], locator, original, heights,
                                            _page_width(document) / 12700)
                      if locator.get('locator_kind') == 'page_table' else None)
        borders = (_pdf_table_borders(self.artifacts, loaded['document'], locator)
                   if locator.get('locator_kind') == 'page_table' else None)
        expanded_heights = ([heights[row] for row in plan['row_origins']]
                            if heights is not None and len(heights) == original['row_count'] else None)
        count = part.get('header_row_count')
        if count is None:
            count = _native_header_count(loaded['unit']) or 0
        if plan['context']:
            document.add_paragraph(plan['context'])
        choices = self._response_choices(target, units, chapter_id)
        fills = [{'row': row, 'column': plan['response_column'],
                  'text': self._row_answer(choices, row_id, chapter_id, target['target_id'])}
                 for row_id, row in plan['row_positions'].items()]
        self.table(document, plan['grid'], fills, chapter_id, target['target_id'], header_count=count,
                   row_heights=expanded_heights, typography=typography, borders=borders, source_rows=plan['row_origins'])
        self.gap("export_template_layout_unverified", "已保留原表列、固定文字及来源条款；新增行的分页仍需核对。",
                 chapter_id, target['target_id'])

    def _write_prose_response(self, document, entries):
        table = document.add_table(rows=len(entries) + 1, cols=2)
        table.style = "Table Grid"
        _table_layout(document, table, [_page_width(document) * 0.65, _page_width(document) * 0.35], 1)
        table.cell(0, 0).text, table.cell(0, 1).text = "招标要求", "投标响应"
        for ordinal, (text, answer) in enumerate(entries, 1):
            table.cell(ordinal, 0).text = xml_text(text)
            if answer:
                table.cell(ordinal, 1).text = xml_text(answer)

    def _write_native_response(self, document, grid, entries):
        """Draw selected native rows, plus one blank answer column. Do not reprint the reading string."""
        body = list(entries)
        if 0 not in {row for row, _, _ in body} and any(row > 0 for row, _, _ in body):
            header = [""] * grid["column_count"]
            for cell in grid["cells"]:
                if cell["row"] == 0 and cell["column"] < grid["column_count"]:
                    header[cell["column"]] = cell.get("text") or ""
            body.insert(0, (0, header, None))
        columns = grid["column_count"] + 1
        table = document.add_table(rows=len(body), cols=columns)
        table.style = "Table Grid"
        _table_layout(document, table, None, 1 if body and body[0][0] == 0 else 0)
        for ordinal, (source_row, values, answer) in enumerate(body):
            for column, text in enumerate(values):
                table.cell(ordinal, column).text = xml_text(text)
            table.cell(ordinal, columns - 1).text = "投标响应" if source_row == 0 and answer is None else xml_text(answer or "")

    def response_table(self, document, target, units, chapter_id):
        rows = target.get("response_table", {}).get("rows", [])
        if not rows:
            return False
        bound_context = target["response_table"].get("context_source_excerpts", [])
        context_texts = []
        for excerpt in bound_context:
            item = self._describe_excerpt(excerpt)
            if item.get("missing"):
                context_texts.append("（原表共同条件待核对，来源引用已保留）")
                self.gap("export_response_source_unavailable", "该表部分共同条件不可读，保留来源和待核位置。",
                         chapter_id, target["target_id"])
            elif item["kind"] == "prose" and item["text"].strip():
                context_texts.append(item["text"])
        if not context_texts and not bound_context and self._response_context:
            context_texts = list(self._response_context)
            self.gap("export_response_context_continued",
                     "本表未单独绑定共同条件，已沿用上一张响应表已绑定的条件展示。", chapter_id, target["target_id"])
        if context_texts:
            self._response_context = list(context_texts)
            document.add_paragraph("\n".join(context_texts))
        choices = self._response_choices(target, units, chapter_id)
        described = []
        for row in rows:
            parts = []
            for excerpt in row["source_excerpts"]:
                item = self._describe_excerpt(excerpt)
                if item.get("missing"):
                    self.gap("export_response_source_unavailable", "该行部分原文不可读，保留来源和待核位置。",
                             chapter_id, target["target_id"])
                parts.append(item)
            described.append((row, parts, self._row_answer(choices, row["row_id"], chapter_id, target["target_id"])))
        index = 0
        while index < len(described):
            _, parts, answer = described[index]
            grids = [part for part in parts if part["kind"] == "grid"]
            if not grids:
                prose_rows = []
                while index < len(described):
                    row, parts, answer = described[index]
                    if any(part["kind"] == "grid" for part in parts):
                        break
                    prose_rows.append(("\n".join(part["text"] for part in parts), answer))
                    index += 1
                if prose_rows:
                    self._write_prose_response(document, prose_rows)
                continue
            unit_id = grids[0]["unit_id"]
            if len({part["unit_id"] for part in grids}) != 1:
                self._write_split_native_row(document, parts, answer)
                index += 1
                continue
            grid = grids[0]["grid"]
            native_rows = []
            while index < len(described):
                row, parts, answer = described[index]
                grids = [part for part in parts if part["kind"] == "grid"]
                if not grids or len({part["unit_id"] for part in grids}) != 1 or grids[0]["unit_id"] != unit_id:
                    break
                prose = "\n".join(part["text"] for part in parts if part["kind"] == "prose" and part["text"].strip())
                for ordinal, native in enumerate(grids):
                    values = list(native["values"])
                    if prose and ordinal == len(grids) - 1:
                        values[-1] = "\n".join(part for part in (values[-1], prose) if part.strip())
                    native_rows.append((native["row"], values, answer if ordinal == 0 else ""))
                index += 1
            self._write_native_response(document, grid, native_rows)
        return True

    def _write_split_native_row(self, document, parts, answer):
        prose = "\n".join(part["text"] for part in parts if part["kind"] == "prose" and part["text"].strip())
        grids = [part for part in parts if part["kind"] == "grid"]
        for ordinal, native in enumerate(grids):
            values = list(native["values"])
            if prose and ordinal == len(grids) - 1:
                values[-1] = "\n".join(part for part in (values[-1], prose) if part.strip())
            self._write_native_response(document, native["grid"],
                                        [(native["row"], values, answer if ordinal == 0 else "")])

    def attachment(self, document, attachment, chapter_id):
        reference = attachment["artifact_ref"]
        try:
            path = self.artifacts.path(reference)
        except Exception as exc:
            self.gap("export_attachment_unavailable", f"{attachment['title']}原件不可用：{type(exc).__name__}。", chapter_id)
            document.add_paragraph(f"{attachment['title']}：待补原件。")
            return
        key = reference["sha256"]
        if key not in self.attachments:
            extension = mimetypes.guess_extension(reference["media_type"]) or ".bin"
            self.attachments[key] = {**attachment,
                "package_path": f"attachments/{len(self.attachments) + 1:03d}-{key[:12]}{extension}",
                "embedded": False, "chapter_ids": [], "occurrences": []}
        manifest = self.attachments[key]
        if chapter_id not in manifest["chapter_ids"]:
            manifest["chapter_ids"].append(chapter_id)
        occurrence = {"material_id": attachment["material_id"], "title": attachment["title"], "chapter_id": chapter_id}
        if occurrence not in manifest["occurrences"]:
            manifest["occurrences"].append(occurrence)
        document.add_paragraph(attachment["title"])
        try:
            media_type = reference["media_type"]
            if media_type.startswith("image/"):
                _image(document, self.artifacts.read_bytes(reference))
            elif media_type == "application/pdf":
                _pdf(document, path)
            else:
                document.add_paragraph("（真实原件随交付包附送）")
                self.gap("export_attachment_not_embedded", f"{attachment['title']}原件已附送，尚未嵌入正文。", chapter_id)
                return
            manifest["embedded"] = True
        except Exception as exc:
            document.add_paragraph("（真实原件随交付包附送）")
            self.gap("export_attachment_not_embedded", f"{attachment['title']}未完整嵌入：{type(exc).__name__}；原件仍随包附送。",
                     chapter_id)

    def writing_unit(self, document, unit, chapter_id, blocked_forms=(), manual_forms=(), response_tables=(),
                    templated_forms=(), shown_requirements=()):
        blocks = []
        for block in unit.get("blocks", []):
            target_ids = set(block.get("target_ids") or unit.get("target_ids", []))
            if target_ids and target_ids.issubset(self.note_targets):
                continue
            if target_ids and target_ids.issubset(blocked_forms):
                manual = target_ids.issubset(manual_forms)
                self.gap("export_manual_content_omitted" if manual else "export_form_content_unplaced",
                         "人工填写位置未采用生成正文。" if manual else
                         "该原格式没有可填写网格，未另行追加生成声明；补充说明须安排独立正文位置。", chapter_id)
            else:
                block, blanked = _blank_uncited_signatory(block, unit)
                if blanked:
                    self.gap("export_enterprise_fact_pending",
                             "保证金金额或签署人没有企业资料，单元格留空待补。", chapter_id)
                blocks.append(block)
        for block in blocks:
            _block(document, block)
            if block["kind"] == "paragraph" and (block.get("headers") or block.get("rows")):
                self.gap("block_kind_mismatch", "段落块同时携带表格字段，已完整保留段落及表格内容。", chapter_id)
        for attachment in unit.get("attachments", []):
            self.attachment(document, attachment, chapter_id)
        for gap in unit.get("gaps", []):
            self.gap("authoring_content_gap", gap, chapter_id)
        has_blocks = any(block.get("text", "").strip() or block.get("headers") or block.get("rows") for block in blocks)
        targets = set(unit.get("target_ids") or [])
        table_only = bool(targets) and targets.issubset(response_tables)
        form_already_rendered = bool(targets) and targets.issubset(templated_forms)
        requirement_shown = bool(targets) and targets.issubset(shown_requirements)
        if not table_only and not form_already_rendered and not requirement_shown and (unit["status"] == "placeholder"
                               or not (has_blocks or unit.get("cell_fills") or unit.get("attachments"))):
            document.add_paragraph("（本部分内容待补）")
            self.gap("export_content_pending", "写作任务尚未形成完整内容，保留当前位置。", chapter_id)

    def chapter(self, document, chapter, path, *, heading=True, numbering_id=None):
        chapter_id = chapter["chapter_id"]
        chapter_start = len(document.element.body) - 1
        rendered_heading = None
        heading_paragraph = None
        if heading:
            path = self.display_paths.get(chapter_id, path)
            rendered_heading = self.catalog_titles.get(chapter_id) or _display_title(chapter['title'])
            heading_level = self.rendered_levels.get(chapter_id, len(path))
            paragraph = document.add_heading(rendered_heading, level=min(max(heading_level, 1), 9))
            heading_paragraph = paragraph._p
            if numbering_id is not None and chapter_id not in self.catalog_titles and not _SOURCE_NUMBERED.match(rendered_heading.strip()):
                # Word has nine native levels; a private list preserves a deeper host label without advancing level nine.
                if len(path) > 9:
                    numbering_id = _heading_numbering(document, path)
                properties = paragraph._p.get_or_add_pPr().get_or_add_numPr()
                properties.get_or_add_ilvl().val = min(max(len(path) - 1, 0), 8)
                properties.get_or_add_numId().val = numbering_id
            add_bookmark(paragraph._p, chapter_id)
        units = self.units.get(chapter_id, [])
        targets = chapter.get("targets", [])
        reference_only = {target['target_id'] for target in targets
            if target['kind'] == 'narrative' and not target.get('manual_fill', False)
            and not any(target.get(field) for field in ('rule_refs', 'source_refs', 'source_excerpts',
                                                       'project_context_excerpts', 'template_refs', 'response_table'))
            and target.get('related_target_ids')
            and all(identity in self.locations and identity != target['target_id']
                    for identity in target['related_target_ids'])}
        forms, grid_forms = {}, set()
        form_ids = {target["target_id"] for target in targets if target["kind"] == "form"}
        manual_forms = {target["target_id"] for target in targets
                        if target["kind"] == "form" and target.get("manual_fill", False)}
        for target in targets:
            if target["kind"] != "form" and not target.get("template_refs"):
                continue
            selected = forms[target["target_id"]] = {}
            for part in target.get("template_refs", []):
                try:
                    selected[template_part_key(part)] = part
                except (KeyError, TypeError, ValueError):
                    self.gap("export_source_unavailable", "原格式选择无效，保留待补位置。",
                             chapter_id, target["target_id"])
            for part in selected.values():
                try:
                    if self.load_template(part)["unit"].get("grid"):
                        grid_forms.add(target["target_id"])
                except Exception:
                    # Rendering below records the unavailable part without substituting its whole unit.
                    continue
        if heading and len(targets) > 1:
            intro, original = targets[:2]
            parts = forms.get(original['target_id'], {})
            if (intro['kind'] == 'form' and _carried_source(intro) and not forms.get(intro['target_id'])
                    and original['target_id'] in grid_forms & form_ids and parts
                    and all(part.get('header_row_count') == 0 for part in parts.values())):
                paragraph.paragraph_format.page_break_before = True
        blocked_forms = (form_ids - grid_forms) | manual_forms
        templated_forms = {identity for identity, parts in forms.items() if parts}
        row_owners = {row["row_id"]: target["target_id"] for target in targets
                      for row in (target.get("response_table") or {}).get("rows", [])}
        for unit in units:
            allowed = {_source_key(part["source_ref"]) for target_id in unit.get("target_ids", [])
                       if target_id in form_ids for part in forms.get(target_id, {}).values()}
            for fill in unit.get("cell_fills", []):
                if _source_key(fill["source_ref"]) not in allowed:
                    self.gap("export_cell_fill_unplaced", "填值来源不属于本写作任务响应位置的原格式。", chapter_id)
            for fill in unit.get("row_fills", []):
                if row_owners.get(fill["row_id"]) not in unit.get("target_ids", []):
                    self.gap("export_row_fill_unplaced", "行应答无法绑定当前任务的实际响应行，要求保持不变。", chapter_id)
        rendered, unit_anchors = set(), {}
        response_tables = {target["target_id"] for target in targets
                           if (target.get("response_table") or {}).get("rows")}
        shown_requirements = set()
        carried_ids = {target["target_id"] for target in targets
                       if _carried_source(target) and not forms.get(target["target_id"])}
        for target_index, target in enumerate(targets):
            start_index = len(document.element.body) - 1
            heading_only = False
            target_id = target["target_id"]
            if target.get("subject"):
                subject = document.add_paragraph(target["subject"], style="Caption")
                subject.paragraph_format.keep_with_next = True
            if self._show_bound_requirements(document, target, chapter_id):
                shown_requirements.add(target_id)
            related = []
            for identity in dict.fromkeys(target.get("related_target_ids", [])):
                if identity in self.locations and identity != target_id:
                    related.append(self.locations[identity])
                else:
                    self.gap("export_related_target_unavailable", "相关响应位置暂不能定位，原关系保留待核。",
                             chapter_id, target_id)
            if related:
                document.add_paragraph("参见 " + "、".join(dict.fromkeys(related)))
            linked = [(ordinal, unit) for ordinal, unit in enumerate(units) if target_id in unit.get("target_ids", [])]
            native_requested = (target.get('response_table') or {}).get('native_layout') is not None
            native_plan = (self._prepare_native_response(target, list(forms.get(target_id, {}).values()), chapter_id)
                           if native_requested else None)
            if target_id in response_tables and not native_requested:
                self.response_table(document, target, [unit for _, unit in linked], chapter_id)
            if target_id in forms:
                keep_source = (target["kind"] == "form" and not forms[target_id]
                               and target_index + 1 < len(targets)
                               and targets[target_index + 1]["target_id"] in grid_forms & form_ids)
                carried_before = bool(_carried_source(target).strip())
                text_cover = chapter.get('presentation_role') == 'cover' and not forms[target_id]
                wrote = False
                if text_cover and len(target.get('source_refs', [])) == 1:
                    from docreader.tender.signed_cover_layout import write_pdf_cover
                    wrote = write_pdf_cover(document, self.artifacts, self.repository, self.authoring_input,
                                            target['source_refs'][0], _carried_source(target))
                    if not wrote:
                        self.gap('export_cover_layout_unverified', '封面文字及空位已保留，请核对签署栏版式。',
                                 chapter_id, target_id)
                if not wrote and (not forms[target_id] or _carried_source(target) != chapter['title']):
                    wrote = _write_carried_source(document, target, keep_with_next=keep_source,
                                                  heading_text=rendered_heading if target_index == 0 else None,
                                                  keep_blank_lines=text_cover)
                heading_only = carried_before and not wrote and bool(rendered_heading and target_index == 0)
                for part in forms[target_id].values():
                    key = _source_key(part['source_ref'])
                    fills = [fill for _, unit in linked for fill in unit.get('cell_fills', [])
                             if target_id in form_ids and _source_key(fill['source_ref']) == key]
                    if target_id in manual_forms and fills:
                        fills = []
                        self.gap('export_manual_content_omitted', '人工填写表格未采用自动填值。', chapter_id, target_id)
                    if target.get('opening_project_name_excerpt'):
                        from docreader.tender.opening_project_name import opening_project_name_fill

                        host_fill = opening_project_name_fill(
                            self.artifacts, self.authoring_input, target, part, repository=self.repository)
                        if host_fill is not None:
                            fills.append(host_fill)
                        else:
                            self.gap('export_opening_project_name_unverified', '项目名称或原式空格未能核实，请人工填写。',
                                     chapter_id, target_id)
                    if native_plan is not None and template_part_key(part) == template_part_key(native_plan['part']):
                        if fills:
                            self.gap('export_cell_fill_unplaced', '原表格填值未绑定展开后的条款行，未采用。',
                                     chapter_id, target_id)
                        self.native_response_table(document, target, [unit for _, unit in linked], chapter_id, native_plan)
                        continue
                    single_grid = len(grid_forms) == 1 and len(forms[target_id]) == 1
                    self.template(document, part, fills, chapter_id, target_id,
                                  heading=heading_paragraph if single_grid else None)
                if target.get('response_form_pending'):
                    document.add_paragraph('本原式的逐条条款尚未完整展开，须按编制指南核定来源后填写。')
                if wrote or heading_only or forms[target_id]:
                    shown_requirements.add(target_id)
                if target["kind"] == "form" and not forms[target_id] and (target_id not in response_tables or native_requested):
                    if not wrote and not heading_only:
                        document.add_paragraph("（原格式待补）")
                        self.gap("export_template_missing", "该填写位置尚无可用原格式。", chapter_id, target_id)
                    elif wrote:
                        self.gap("export_template_layout_unverified", "已按原文行写出原式，字体和分页仍需核对。", chapter_id, target_id)
            elif _write_carried_source(document, target):
                shown_requirements.add(target_id)
            self.source_context(document, target)
            for ordinal, unit in linked:
                if ordinal not in rendered:
                    has_content = (any(block.get('text', '').strip() or block.get('headers') or block.get('rows')
                                       for block in unit.get('blocks', []))
                                   or unit.get('cell_fills') or unit.get('row_fills') or unit.get('attachments'))
                    if set(unit.get('target_ids', [])).issubset(reference_only) and not has_content:
                        for gap in unit.get('gaps', []):
                            self.gap('authoring_content_gap', gap, chapter_id)
                        rendered.add(ordinal)
                        continue
                    unit_start = len(document.element.body) - 1
                    self.writing_unit(document, unit, chapter_id, blocked_forms, manual_forms,
                                      response_tables, templated_forms, shown_requirements | carried_ids)
                    if len(document.element.body) - 1 > unit_start:
                        unit_anchors[ordinal] = document.element.body[unit_start]
                    rendered.add(ordinal)
            if (not linked and target_id not in reference_only and target_id not in response_tables
                    and not forms.get(target_id) and target_id not in shown_requirements
                    and target_id not in carried_ids):
                document.add_paragraph("（本部分内容待补）")
                self.gap("export_content_pending", "响应位置尚无写作内容。", chapter_id, target_id)
            target_bookmarked = False
            if len(document.element.body) - 1 > start_index:
                add_bookmark(document.element.body[start_index], target_id, "target")
                target_bookmarked = True
            else:
                for ordinal, _ in linked:
                    if ordinal in unit_anchors:
                        add_bookmark(unit_anchors[ordinal], target_id, "target")
                        target_bookmarked = True
                        break
            if not target_bookmarked and heading_only and heading_paragraph is not None:
                add_bookmark(heading_paragraph, target_id, "target")
        for ordinal, unit in enumerate(units):
            if ordinal not in rendered:
                self.writing_unit(document, unit, chapter_id, blocked_forms, manual_forms,
                                  response_tables, templated_forms, shown_requirements)
                self.gap("export_unassigned_content", "写作内容未绑定当前章节的响应位置，已保留在章节末尾。", chapter_id)
        if not heading and len(document.element.body) - 1 > chapter_start:
            add_bookmark(document.element.body[chapter_start], chapter_id)

    def render(self, entries, title, *, include_pending=False):
        entries = _body_entries(entries)
        document = _prepare_document()
        section = document.sections[0]
        section.page_width, section.page_height = Mm(210), Mm(297)
        section.left_margin = section.right_margin = Mm(25)
        section.top_margin = section.bottom_margin = Mm(22)
        normal = cast(Any, document.styles["Normal"])
        normal.font.name, normal.font.size = "宋体", Pt(11)
        normal.element.get_or_add_rPr().rFonts.set(qn("w:eastAsia"), "宋体")
        volumes = [path for chapter, path in entries if chapter.get("is_volume")
                   and chapter.get("presentation_role", "body") != "cover"]
        scope = (entries[0][1] if entries and entries[0][0].get("is_volume")
                 and entries[0][0].get("presentation_role", "body") != "cover"
                 and all(path[:len(entries[0][1])] == entries[0][1] for _, path in entries) else ())
        covers = defaultdict(list)
        for chapter, path in entries:
            if chapter.get("presentation_role", "body") == "cover":
                owner = next((volume for volume in reversed(volumes)
                              if len(volume) < len(path) and path[:len(volume)] == volume), ())
                covers[owner].append((chapter, path))

        def render_covers(owner):
            for chapter, path in covers[owner]:
                self.chapter(document, chapter, path, heading=False)
                document.add_page_break()

        if covers[scope]:
            render_covers(scope)
        else:
            document.add_heading(title, 0)
        catalog = _catalog_rows(entries, _catalog_labels(_literal_pages(self.artifacts, self.authoring_input)))
        base_catalog_titles = {chapter["chapter_id"]: label for label, chapter in catalog if chapter is not None}
        use_source_numbering = _uses_source_numbering(entries, base_catalog_titles)
        if use_source_numbering:
            self.catalog_titles, self.rendered_levels, toc_listed = _build_source_numbering_plan(entries, catalog)
        else:
            self.catalog_titles, self.rendered_levels, toc_listed = {}, {}, None
        _toc(document, entries, self.display_paths, toc_listed)
        starting_path = next((self.display_paths[chapter['chapter_id']] for chapter, _ in entries
                              if chapter['chapter_id'] in self.display_paths), ())
        numbering_id = None if use_source_numbering else _heading_numbering(document, starting_path)
        body_start = len(document.element.body) - 1
        for chapter, path in entries:
            if chapter.get("presentation_role", "body") == "cover":
                continue
            if chapter.get("is_volume"):
                self._response_context = None
            if chapter.get("is_volume") and path != scope:
                render_covers(path)
            self.chapter(document, chapter, path,
                         heading=chapter.get("presentation_role", "body") != "content", numbering_id=numbering_id)
        for element in document.element.body[body_start:-1]:
            if element.tag == qn('w:p') and next(element.iter(qn('w:t')), None) is not None:
                element.get_or_add_pPr().get_or_add_pageBreakBefore().val = True
                break
            if element.tag == qn('w:tbl'):
                first = next(element.iter(qn('w:p')), None)
                if first is not None:
                    first.get_or_add_pPr().get_or_add_pageBreakBefore().val = True
                break
        if include_pending and self.pending_rules:
            document.add_paragraph("尚未归入响应表", style="Title")
            for pending in self.pending_rules:
                document.add_paragraph(pending)
                document.add_paragraph("")
        if include_pending and self.unplaced_targets:
            document.add_paragraph("尚未安排的原响应", style="Title")
            document.add_paragraph("以下原响应已移出正文编排，尚未判定不适用。请在大纲编排的“响应安排”中选择位置后保存；原式及来源引用保留在交付底稿中。")
            for target in self.unplaced_targets:
                document.add_paragraph(target["purpose"])
                document.add_paragraph("安排位置或核定结果：________（人工填写）")
        if include_pending and self.pending_reviews:
            document.add_paragraph("适用性与来源待核", style="Title")
            document.add_paragraph("由投标编制人员结合原件、企业身份及招标澄清核定，未核定前不视为已满足。")
            for issue in self.pending_reviews:
                document.add_paragraph(issue["detail"])
                document.add_paragraph("处理结果：________（人工核定）")
        field = OxmlElement("w:fldSimple")
        field.set(qn("w:instr"), "PAGE")
        # Word rejects a simple field that has no result run.
        run = OxmlElement("w:r")
        text = OxmlElement("w:t")
        text.text = "1"
        run.append(text)
        field.append(run)
        section.footer.paragraphs[0]._p.append(field)
        output = BytesIO()
        document.save(output)
        raw = output.getvalue()
        reference = self.artifacts.put_bytes(raw, DOCX_MEDIA_TYPE)
        if self.render_pdf is None:
            return reference
        render = self.render_pdf
        from docreader.tender.toc_layout import LayoutError, finalize_toc
        renders = []

        def render_pdf(candidate):
            candidate_ref = self.artifacts.put_bytes(candidate, DOCX_MEDIA_TYPE)
            pdf, engine = render(candidate)
            pdf_ref = self.artifacts.put_bytes(pdf, 'application/pdf')
            renders.append({'docx_ref': candidate_ref, 'pdf_ref': pdf_ref, 'renderer_identity': engine})
            return pdf, engine

        try:
            final, receipt = finalize_toc(raw, render_pdf)
            delivered = self.artifacts.put_bytes(final, DOCX_MEDIA_TYPE)
            report = {**receipt, 'title': title, 'source_ref': reference, 'artifact_ref': delivered,
                      'renders': renders}
            if renders and receipt.get('pdf_sha256') == renders[-1]['pdf_ref']['sha256']:
                report['pdf_ref'] = renders[-1]['pdf_ref']
        except LayoutError as error:
            candidate = self.artifacts.put_bytes(error.candidate_docx or raw, DOCX_MEDIA_TYPE)
            delivered = reference
            report = {**error.receipt, 'status': 'unverified', 'error_code': error.code,
                      'title': title, 'source_ref': reference, 'artifact_ref': delivered,
                      'candidate_ref': candidate, 'docx_sha256': delivered['sha256'], 'renders': renders}
            self.gap('export_layout_unverified',
                     f'“{title}”目录页码尚未核定；原稿和候选均保留，可重试布局或在Word更新域并确认保存。', None)
        self.layout_reports.append(report)
        return delivered


def export_authoring_document(artifacts, outline: dict, writing_units: list[dict],
                              review_issues: list[dict] | None = None, *, requirements: dict | None = None,
                              coverage: dict | None = None, render_pdf=None) -> dict:
    """Return immutable DOCX/ZIP references; source and business gaps remain deliverable."""
    from docreader.tender.source_body import validate_outline_source_bodies
    validate_outline_source_bodies(artifacts, outline)
    entries = list(_walk(outline.get("chapters", [])))
    ledger = build_ledger(outline)
    assembler = _Assembler(artifacts, writing_units, review_issues, entries, render_pdf=render_pdf,
                           authoring_input=outline.get('authoring_input'))
    assembler.pending_reviews = pending_outline_issues(outline)
    assembler.gaps.extend({'code': issue['code'], 'detail': issue['detail'],
                           **({'target_id': issue['target_id']} if issue.get('target_id') else {})}
                          for issue in assembler.pending_reviews)
    assembler.unplaced_targets = outline.get("unplaced_targets", [])
    for target in assembler.unplaced_targets:
        assembler.gap("export_target_unassigned", "原响应“" + target["purpose"]
                      + "”尚未安排到章节；请在大纲编排的响应安排中重新安排或核对，移除不表示本次不适用。",
                      None, target["target_id"])
    if requirements is not None:
        rules = {_requirement_key(entry["rule_ref"]): entry.get("rule") for entry in requirements.get("rules", [])}
        chapters_by_target = {target["target_id"]: chapter["chapter_id"] for chapter, _ in entries
                              for target in chapter.get("targets", [])}
        locations = [(entry["rule_ref"], chapters_by_target.get(entry["target_id"]), entry["target_id"])
                     for entry in ledger if entry["rule_ref"] is not None and entry["target_id"] in chapters_by_target]
        located = {_requirement_key(ref) for ref, _, _ in locations}
        locations.extend((entry["rule_ref"], None, None) for entry in requirements.get("rules", [])
                         if _requirement_key(entry["rule_ref"]) not in located)
        for reference, chapter_id, target_id in locations:
            rule = rules.get(_requirement_key(reference))
            if not isinstance(rule, dict) or not rule.get("text"):
                assembler.gap("export_requirement_unavailable", "已保留要求位置及引用，具体内容尚待核对。",
                              chapter_id, target_id)
                continue
            evidence = rule.get("evidence")
            if not evidence or not isinstance(evidence, list) or any(
                    not isinstance(item, dict) or not isinstance(item.get("quote"), str) for item in evidence):
                assembler.gap("export_requirement_evidence_unverified", "已有原文依据结构需核对，原值保留在底稿中。",
                              chapter_id, target_id)
        assigned = {_requirement_key(entry["rule_ref"]) for entry in ledger
                    if entry["rule_ref"] is not None and entry["resolution"] != "pending"}
        for entry in requirements.get("rules", []):
            if _requirement_key(entry["rule_ref"]) not in assigned:
                text = (entry.get("rule") or {}).get("text")
                if isinstance(text, str) and text.strip():
                    assembler.pending_rules.append(text)
                assembler.gap("export_requirement_unassigned", "底稿中有尚未安排正文或交付位置的要求，完整内容保留在底稿中。", None)
    chapter_ids = {chapter["chapter_id"] for chapter, _ in entries}
    for chapter_id in assembler.units:
        if chapter_id in chapter_ids:
            continue
        assembler.gap("export_unassigned_content", "内容的章节已不在当前大纲中，保留在补充内容中。", chapter_id)
        entries.append(({"chapter_id": chapter_id, "title": "补充内容", "targets": []}, (len(entries) + 1,)))
    assembler.display_paths = _display_paths(entries)
    docx_ref = assembler.render(entries, "投标文件", include_pending=True)
    volumes = []
    publish_volumes = not any(issue.get("code") == "outline_assembly_unavailable"
                              for issue in outline.get("issues", []))
    for chapter, path in _body_entries(entries):
        if publish_volumes and chapter.get("is_volume"):
            subtree = [(value, value_path) for value, value_path in entries if value_path[:len(path)] == path]
            reference = assembler.render(subtree, chapter["title"])
            volumes.append({"chapter_id": chapter["chapter_id"], "title": chapter["title"],
                "artifact_ref": reference, "package_path": f"volumes/{len(volumes) + 1:03d}.docx"})
    # Repeated uses in a main file and a volume share a single diagnostic entry.
    gaps = list({json.dumps(gap, ensure_ascii=False, sort_keys=True): gap for gap in assembler.gaps}.values())
    attachments = list(assembler.attachments.values())
    manifest = {"schema_version": 2, "document": {"artifact_ref": docx_ref, "package_path": "投标文件.docx"},
                "volumes": volumes, "attachments": attachments}
    requirement_files = []
    layout_ref = None
    if assembler.layout_reports:
        layout_ref = artifacts.put_json({'contract': 'toc_layout_v1',
            'status': 'unverified' if any(r['status'] == 'unverified' for r in assembler.layout_reports) else 'fixed',
            'documents': assembler.layout_reports})
        manifest['layout'] = {'artifact_ref': layout_ref, 'package_path': '版式核对.json'}
        requirement_files.append(manifest['layout'])
    if requirements is not None:
        if assembler.unplaced_targets:
            requirements = {**requirements, "unplaced_targets": assembler.unplaced_targets}
        manifest["requirements"] = {"artifact_ref": artifacts.put_json(requirements), "package_path": "招标要求底稿.json"}
        requirement_files.append(manifest["requirements"])
    elif assembler.unplaced_targets:
        manifest["unplaced_targets"] = {"artifact_ref": artifacts.put_json(assembler.unplaced_targets),
                                        "package_path": "未安排响应.json"}
        requirement_files.append(manifest["unplaced_targets"])
    notes = artifacts.put_bytes(_submission_notes(outline, requirements, gaps, artifacts, ledger).encode(), "text/markdown")
    manifest["submission_notes"] = {"artifact_ref": notes, "package_path": "提交要求与待办.md"}
    coverage_file = None
    if coverage is not None:
        coverage_ref = artifacts.put_json(coverage)
        coverage_file = {"artifact_ref": coverage_ref, "package_path": "覆盖结算.json"}
        manifest["coverage"] = coverage_file
    output = BytesIO()
    with ZipFile(output, "w", compression=ZIP_DEFLATED) as archive:
        for entry in [manifest["document"], *volumes, *attachments, *requirement_files, manifest["submission_notes"],
                      *([coverage_file] if coverage_file else [])]:
            archive.write(artifacts.path(entry["artifact_ref"]), entry["package_path"])
        archive.writestr("manifest.json", json.dumps(manifest, ensure_ascii=False, indent=2))
        archive.writestr("待补事项.json", json.dumps(gaps, ensure_ascii=False, indent=2))
    return {"docx_ref": docx_ref, "package_ref": artifacts.put_bytes(output.getvalue(), "application/zip"),
            **({'layout_ref': layout_ref} if layout_ref is not None else {}),
            "attachments": [{key: attachment[key] for key in ("material_id", "title", "artifact_ref")}
                            for attachment in attachments], "gaps": gaps}
