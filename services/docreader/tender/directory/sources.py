"""Build the directory-reading projection from registered frozen sources."""
import hashlib
import json

from docreader.tender.directory.layout import _document_continuations, _grid_catalog, _grid_parts, _layout_decoration, _reading_pages
from docreader.tender.directory.source_binding import DirectoryPlanRejected, _Source


class _FrozenLayout(dict):
    """Keep the host proof outside the serialized directory reading contract."""

    def bind_layout(self, raw_sha256):
        self.layout_proof = raw_sha256, self._layout_digest()

    def has_layout_proof(self, raw_sha256):
        return getattr(self, 'layout_proof', None) == (raw_sha256, self._layout_digest())

    def _layout_digest(self):
        encoded = json.dumps([self.get(key) for key in ('document_id', 'pages', 'line_units')],
                             ensure_ascii=False, separators=(',', ':'))
        return hashlib.sha256(encoded.encode()).hexdigest()


def documents_from_frozen(artifacts, frozen):
    """Project registered documents in their stored order. One file stays one file."""
    from docreader.tender.evidence.references import EvidenceRepository

    documents = []
    repository = EvidenceRepository(artifacts)
    for record in frozen.get('documents', []):
        index = repository.source_index(record['source_index_ref'])
        pages, line_units, ocr_issues, unread_pages = _reading_pages(artifacts, index.raw)
        document = {'document_id': record['document_id'], 'role': record['role'], 'pages': pages,
                    'line_units': line_units, 'ocr_issues': ocr_issues, 'unread_pages': unread_pages,
                    'template_parts': _grid_parts(index, record['source_index_ref']), 'grids': _grid_catalog(index),
                    'layout_decoration': _layout_decoration(pages),
                    'continuations': _document_continuations(index.raw, pages, unread_pages),
                    'body_projection': list(index.raw.get('body_projection') or [])}
        if index.raw.get('literal_source_ref') and not any(
                issue['code'] == 'outline_directory_layout_rejected' for issue in ocr_issues):
            document = _FrozenLayout(document)
            document.bind_layout(record['raw_ref']['sha256'])
        documents.append(document)
        source_reviews = _frozen_source_reviews(record, index.raw)
        if source_reviews:
            documents[-1]['source_review_issues'] = source_reviews
    if not documents:
        raise DirectoryPlanRejected('directory source requires the registered documents')
    return documents


def _frozen_source_reviews(record, raw):
    name = record.get('file_name') or record['document_id']
    reasons = {'applicability_pending': '已读取，适用关系待核',
               'unsupported': '格式暂不支持读取', 'unreadable': '内容无法读取'}
    issues = [{'code': 'outline_directory_attachment_unconfirmed',
               'detail': f'{name} 内嵌附件 {unit_id}（{" / ".join(entry["names"])}）{reasons[entry["status"]]}'}
              for unit_id, entry in (raw.get('embedded_sources') or {}).items()]
    if not raw.get('literal_source_ref'):
        return issues
    images = {}
    for unit in raw['units']:
        if unit.get('kind') != 'image_region':
            continue
        unit_id, locator = unit['unit_id'], unit['locator']
        ocr = raw.get('ocr', {}).get(unit_id, {})
        if ocr.get('status') == 'complete' and not ocr.get('issues'):
            continue
        ref = raw.get('images', {}).get(locator.get('image_key'), {})
        identity = ref.get('sha256') or unit_id
        images.setdefault(identity, []).append(locator.get('page_ordinal'))
    for group in group_unread_images(raw):
        pages = '、'.join(str(page + 1) for page in group['pages'])
        place = f'第{pages}页' if pages else '无页码定位'
        issues.append({'code': 'outline_directory_image_unconfirmed',
                       'detail': f'{name} {place}，图片 {group["identity"][:16]} 共 {group["count"]} 处，内容或用途待核。'})
    return issues


def group_unread_images(raw):
    """One pending item per image hash, listing every unread page."""
    images = {}
    for unit in raw.get('units') or []:
        if unit.get('kind') != 'image_region':
            continue
        unit_id, locator = unit['unit_id'], unit.get('locator') or {}
        ocr = (raw.get('ocr') or {}).get(unit_id, {})
        if ocr.get('status') == 'complete' and not ocr.get('issues'):
            continue
        ref = (raw.get('images') or {}).get(locator.get('image_key'), {})
        identity = ref.get('sha256') or unit_id
        images.setdefault(identity, []).append(locator.get('page_ordinal'))
    groups = []
    for identity, positions in images.items():
        pages = sorted({page for page in positions if isinstance(page, int)})
        groups.append({'identity': identity, 'pages': pages, 'count': len(positions)})
    return groups


def reading_payload(documents, identity=None):
    """Numbered lines for one directory plan. The model returns locations, not this text."""
    _Source(documents)
    view = []
    for document in documents:
        view.append({'document_id': document['document_id'], 'role': document['role'], 'pages': [
            {'page': number, 'lines': [{'line': line, 'text': text} for line, text in enumerate(page.splitlines())]}
            for number, page in enumerate(document['pages'])]})
    payload = {'documents': view}
    if identity:
        payload['source_version'] = identity.get('source_version')
        payload['domain_revision'] = identity.get('domain_revision')
    return payload
