"""Structured directory, scope, and source selection contracts."""
from enum import StrEnum
from typing import Annotated

from pydantic import BeforeValidator, Field

from docreader.tender.schema import Contract, Identity, NonnegativeInt, ResponseTargetKind, Text


class DirectoryDepth(StrEnum):
    SELF = "self"
    CHILDREN = "children"
    SUBTREE = "subtree"


class DirectoryPresentation(StrEnum):
    SECTION = "section"
    CONTENT = "content"
    COVER = "cover"


class RequirementScope(StrEnum):
    CHAPTER = "chapter"
    CHAPTERS = "chapters"
    DOCUMENT = "document"
    UNASSIGNED = "unassigned"


def _wire(enum):
    def parse(value):
        if isinstance(value, enum):
            return value
        if isinstance(value, str):
            return enum(value)
        raise ValueError(f'{enum.__name__} expects a string')
    return BeforeValidator(parse)


WireDepth = Annotated[DirectoryDepth, _wire(DirectoryDepth)]
WirePresentation = Annotated[DirectoryPresentation, _wire(DirectoryPresentation)]
WireScope = Annotated[RequirementScope, _wire(RequirementScope)]


class DirectoryPoint(Contract):
    document_id: Identity
    page: NonnegativeInt
    line: NonnegativeInt


class DirectoryWindow(Contract):
    document_id: Identity
    page: NonnegativeInt
    start_line: NonnegativeInt
    end_line: NonnegativeInt


class DirectorySubject(Contract):
    source: DirectoryWindow
    role: Text


class DirectoryNode(Contract):
    id: Identity
    heading: DirectoryPoint
    body_windows: list[DirectoryWindow]
    response_kind: ResponseTargetKind
    subjects: list[DirectorySubject] = Field(default_factory=list)
    content_start: DirectoryPoint | None = None
    parent_id: Identity | None = None
    name: Text | None = None


class DirectoryEntry(Contract):
    name: DirectoryPoint
    excluded_by: list[DirectoryWindow] = Field(default_factory=list)


class DirectoryComposition(Contract):
    priority_basis: list[DirectoryWindow] = Field(default_factory=list)
    entries: list[DirectoryEntry] = Field(default_factory=list)


class DirectoryItem(Contract):
    node_id: Identity | None = None
    entry: NonnegativeInt | None = None
    depth: WireDepth
    presentation: WirePresentation
    condition: DirectoryWindow | None = None
    clause: list[DirectoryWindow] = Field(default_factory=list)


class DirectoryScope(Contract):
    title: DirectoryPoint | None = None
    items: list[DirectoryItem] = Field(default_factory=list)


class DirectoryExclusion(Contract):
    node_id: Identity
    source: DirectoryWindow


class FormatBinding(Contract):
    id: Identity
    source: DirectoryWindow
    response_node_id: Identity
    reference_node_ids: list[Identity] = Field(default_factory=list)


class DirectoryPlan(Contract):
    nodes: list[DirectoryNode] = Field(default_factory=list)
    composition: DirectoryComposition = Field(default_factory=DirectoryComposition)
    scopes: list[DirectoryScope] = Field(default_factory=list)
    excluded: list[DirectoryExclusion] = Field(default_factory=list)
    source_only: list[Identity] = Field(default_factory=list)
    format_bindings: list[FormatBinding] = Field(default_factory=list)


class ReadingDirectoryPlan(DirectoryPlan):
    reading_only_sources: list[DirectoryPoint] = Field(default_factory=list)


class RequirementAssignment(Contract):
    document_id: Identity
    page: NonnegativeInt
    start_line: NonnegativeInt
    end_line: NonnegativeInt
    continuation_windows: list[DirectoryWindow] = Field(default_factory=list)
    scope: WireScope
    chapter_ids: list[Identity] = Field(default_factory=list)


class RequirementPlan(Contract):
    assignments: list[RequirementAssignment] = Field(default_factory=list)


class RequirementAdjudicationScope(StrEnum):
    CHAPTER = "chapter"
    CHAPTERS = "chapters"
    DOCUMENT = "document"
    PROCEDURE = "procedure"
    NOT_APPLICABLE = "not_applicable"
    UNASSIGNED = "unassigned"


class RequirementAdjudication(Contract):
    item_ids: list[Identity]
    scope: Annotated[RequirementAdjudicationScope, _wire(RequirementAdjudicationScope)]
    chapter_ids: list[Identity] = Field(default_factory=list)
    basis_windows: list[DirectoryWindow] = Field(default_factory=list)


class MaterialAssignment(Contract):
    chapter_id: Identity
    document_id: Identity
    page: NonnegativeInt
    start_line: NonnegativeInt
    end_line: NonnegativeInt


class TableHeaderDecision(Contract):
    table_id: Identity
    count: NonnegativeInt | None


class DirectoryAdjudicationAction(StrEnum):
    CURRENT = "current"
    ALTERNATIVE = "alternative"
    SUBJECTS_ALTERNATIVE = "subjects_alternative"
    REFERENCE = "reference"
    NOT_APPLICABLE_REFERENCE = "not_applicable_reference"
    CONTAINER = "container"
    CONDITIONAL = "conditional"
    UNRESOLVED = "unresolved"


class DirectoryAdjudication(Contract):
    case_id: Identity
    action: Annotated[DirectoryAdjudicationAction, _wire(DirectoryAdjudicationAction)]
    basis_windows: list[DirectoryWindow] = Field(default_factory=list)
    chapter_ids: list[Identity] = Field(default_factory=list)


class DirectoryChapterTitle(Contract):
    title_id: Identity
    title: Text = Field(max_length=40)


class ResponseFormSelection(Contract):
    table_id: Identity
    mandate_windows: list[DirectoryWindow] = Field(min_length=1)
    source_windows: list[DirectoryWindow] = Field(min_length=1)


class MaterialPlan(Contract):
    assignments: list[MaterialAssignment] = Field(default_factory=list)
    table_headers: list[TableHeaderDecision] = Field(default_factory=list)
    directory_adjudications: list[DirectoryAdjudication] = Field(default_factory=list)
    chapter_titles: list[DirectoryChapterTitle] = Field(default_factory=list)


class NativeMaterialPlan(MaterialPlan):
    response_forms: list[ResponseFormSelection] = Field(default_factory=list)


class WorkKind(StrEnum):
    GOODS = "goods"
    SERVICE = "service"
    WORKS = "works"
    UNRESOLVED = "unresolved"


WireKind = Annotated[WorkKind, _wire(WorkKind)]


class ClassificationItem(Contract):
    kind: WireKind
    document_id: Identity
    page: NonnegativeInt
    start_line: NonnegativeInt
    end_line: NonnegativeInt


class ClassificationPlan(Contract):
    items: list[ClassificationItem] = Field(default_factory=list)
    requirement_adjudications: list[RequirementAdjudication] = Field(default_factory=list)


class ParameterItem(Contract):
    document_id: Identity
    page: NonnegativeInt
    start_line: NonnegativeInt
    end_line: NonnegativeInt
    content_start_line: NonnegativeInt
    continuation_windows: list[DirectoryWindow] = Field(default_factory=list)
    title: Text | None = Field(default=None, max_length=40)


class ParameterChapter(Contract):
    chapter_id: Identity
    items: list[ParameterItem] = Field(default_factory=list)


class ParameterPlan(Contract):
    chapters: list[ParameterChapter] = Field(default_factory=list)
