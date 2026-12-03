//! PostgreSQL adapter for the knowledge-base-owned `KnowledgeRetrievalPort`.
//!
//! This is the only matching-facing implementation allowed to inspect live
//! knowledge rows.  A single query returns complete document/chunk snapshots;
//! callers receive owned DTOs and must freeze them immediately.

use crate::knowledge_retrieval::{
    CompanyEvidenceRequestV1, EligibleEvidenceVersionV1, EmbeddingRevisionV2,
    FrozenRetrievalPolicyIdentityV1, KNOWLEDGE_EVIDENCE_CONTRACT_V1,
    KNOWLEDGE_EVIDENCE_CONTRACT_V2, KNOWLEDGE_EVIDENCE_SCHEMA_V1, KNOWLEDGE_EVIDENCE_SCHEMA_V3,
    KnowledgeEvidenceBatchV1, KnowledgeEvidenceBatchV3, KnowledgeEvidenceHitV1,
    KnowledgeEvidenceHitV3, KnowledgeEvidenceMediaV1, KnowledgeEvidenceScopeV2,
    KnowledgeRetrievalError, KnowledgeRetrievalPort, KnowledgeRetrievalPortV3,
    KnowledgeSourceTypeV2, ProductEvidenceRequestV1, RETRIEVAL_TRUSTED_SOURCE_TYPES_V2,
    RerankRevisionV2, RetrievalPolicyIdentityV1, RetrievalPolicyV2, UTF8_BYTE_OFFSET_UNIT,
    validate_evidence_batch, validate_evidence_batch_v3,
};
use async_trait::async_trait;
use rust_decimal::{Decimal, RoundingStrategy};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::{collections::BTreeMap, collections::HashMap, collections::HashSet, sync::Arc};
use uuid::Uuid;

/// `$1` is the workspace kind. A product line only sees products.
/// A company workspace only sees libraries.
macro_rules! workspace_product_kind_sql {
    () => {
        "(($1='product_line' AND p.kind='product') OR ($1='company' AND p.kind='library'))"
    };
}

/// Document `d` is not deleted, not cancelled, enabled, and index-ready.
/// Lexical recall and the exact scope both use it, so a version with no such
/// document stays eligible instead of disappearing from the result.
macro_rules! live_enabled_document_sql {
    () => {
        "d.deleted_at IS NULL AND d.parse_status NOT IN ('deleting','deleted','cancelled') AND d.enable_status='enabled' AND d.index_ready"
    };
}

pub(crate) mod http_v2;
pub(crate) mod rerank_v2;
mod semantic_v2;

const ABSOLUTE_MAX_HITS: u32 = 256;
const ABSOLUTE_MAX_CHUNK_BYTES: u32 = 1_048_576;
const ABSOLUTE_MAX_TOTAL_BYTES: u64 = 16 * 1_048_576;
const V2_MAX_HITS: u32 = 1_000_000;
const V2_MAX_CHUNK_BYTES: u32 = 1_073_741_824;
const V2_MAX_TOTAL_BYTES: u64 = 1_099_511_627_776;

#[derive(Clone)]
pub struct PostgresKnowledgeRetrievalAdapter {
    pool: PgPool,
    semantic_runtime_v2: Option<SemanticRuntimeV2>,
    allow_exact_only_v2_contract_tests: bool,
}

#[derive(Clone)]
struct SemanticRuntimeV2 {
    embedding: semantic_v2::StrictEmbeddingClientV2,
    rerank: rerank_v2::StrictRerankClientV2,
}

struct RetrievalQuery<'a> {
    workspace_kind: &'static str,
    requirement_identity_sha256: &'a str,
    requirement_text: &'a str,
    selected_versions: &'a [Uuid],
    policy: &'a RetrievalPolicyIdentityV1,
}

/// V2 retrieval inputs. `frozen` is absent for a live supported policy and
/// present only when replaying a canonical frozen identity.
struct RetrievalQueryV2<'a> {
    workspace_kind: &'static str,
    request_schema_version: u16,
    requirement_identity_sha256: &'a str,
    requirement_text: &'a str,
    selected_versions: &'a [Uuid],
    policy: &'a RetrievalPolicyIdentityV1,
    frozen: Option<&'a crate::knowledge_retrieval::FrozenRetrievalPolicyIdentityV1>,
}

#[derive(Debug, PartialEq, Eq)]
enum RetrievalContract {
    LexicalV1,
}

fn dispatch_contract(contract_version: &str) -> Result<RetrievalContract, KnowledgeRetrievalError> {
    match contract_version {
        KNOWLEDGE_EVIDENCE_CONTRACT_V1 => Ok(RetrievalContract::LexicalV1),
        KNOWLEDGE_EVIDENCE_CONTRACT_V2 => Err(KnowledgeRetrievalError::InvalidRequest(
            "knowledge-evidence-v2 is not available until the v2 implementation".into(),
        )),
        _ => Err(KnowledgeRetrievalError::InvalidRequest(format!(
            "unsupported knowledge evidence contract: {contract_version}"
        ))),
    }
}

impl PostgresKnowledgeRetrievalAdapter {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            semantic_runtime_v2: None,
            allow_exact_only_v2_contract_tests: false,
        }
    }

    /// Exact-only seam for the exhaustive A/B PostgreSQL contract suite. It is
    /// absent from normal production builds so V2 can never silently emit an
    /// unrereanked semantic tail.
    #[cfg(feature = "knowledge-v2-exact-contract-tests")]
    #[doc(hidden)]
    pub fn new_exact_only_v2_contract_tests(pool: PgPool) -> Self {
        Self {
            pool,
            semantic_runtime_v2: None,
            allow_exact_only_v2_contract_tests: true,
        }
    }

    /// Constructs the fail-closed complete V2 adapter.
    pub(crate) fn new_complete_v2(
        pool: PgPool,
        credentials: Arc<dyn semantic_v2::EmbeddingCredentialResolverV2>,
    ) -> Result<Self, KnowledgeRetrievalError> {
        Ok(Self {
            pool,
            semantic_runtime_v2: Some(SemanticRuntimeV2 {
                embedding: semantic_v2::StrictEmbeddingClientV2::new(credentials.clone())?,
                rerank: rerank_v2::StrictRerankClientV2::new(credentials)?,
            }),
            allow_exact_only_v2_contract_tests: false,
        })
    }

    pub fn new_complete_v2_from_environment(pool: PgPool) -> Result<Self, KnowledgeRetrievalError> {
        Self::new_complete_v2(
            pool,
            Arc::new(semantic_v2::EnvironmentEmbeddingCredentialResolverV2),
        )
    }

    async fn retrieve(
        &self,
        query: RetrievalQuery<'_>,
    ) -> Result<KnowledgeEvidenceBatchV1, KnowledgeRetrievalError> {
        let RetrievalQuery {
            workspace_kind,
            requirement_identity_sha256,
            requirement_text,
            selected_versions,
            policy,
        } = query;
        let RetrievalContract::LexicalV1 = dispatch_contract(&policy.contract_version)?;
        validate_request(
            requirement_identity_sha256,
            requirement_text,
            &policy.contract_version,
            &policy.policy_sha256,
            policy.max_hits,
            policy.max_chunk_bytes,
            policy.max_total_bytes,
        )?;
        require_unique_selected_versions(selected_versions)?;
        let rows = load_lexical_rows(
            &self.pool,
            workspace_kind,
            selected_versions,
            policy.max_chunk_bytes,
        )
        .await?;
        let scope = fold_lexical_candidates(rows, workspace_kind, requirement_text)?;
        require_exact_selected_scope(selected_versions, &scope.eligible_versions)?;
        let hits = lexical_evidence_hits(
            take_lexical_hits(scope.candidates, policy),
            workspace_kind,
            &policy.contract_version,
        );
        let batch = KnowledgeEvidenceBatchV1 {
            schema_version: KNOWLEDGE_EVIDENCE_SCHEMA_V1,
            eligible_versions: scope.eligible_versions.into_values().collect(),
            hits,
        };
        validate_evidence_batch(workspace_kind, &batch, policy)?;
        Ok(batch)
    }
}

/// One lexical row before the hit and byte caps. Higher score wins; ties break
/// by product, version, document, then chunk id.
struct LexicalCandidate {
    score: Decimal,
    product_id: Uuid,
    product_version_id: Uuid,
    document_id: Uuid,
    source_chunk_id: Uuid,
    file_name: String,
    chunk_utf8: String,
}

fn take_lexical_hits(
    mut ranked: Vec<LexicalCandidate>,
    policy: &RetrievalPolicyIdentityV1,
) -> Vec<LexicalCandidate> {
    ranked.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then(left.product_id.cmp(&right.product_id))
            .then(left.product_version_id.cmp(&right.product_version_id))
            .then(left.document_id.cmp(&right.document_id))
            .then(left.source_chunk_id.cmp(&right.source_chunk_id))
    });
    let mut chosen = Vec::new();
    let mut chosen_chunks = HashSet::new();
    let mut chosen_bytes = 0u64;
    for candidate in ranked {
        if chosen.len() >= policy.max_hits as usize {
            break;
        }
        if candidate.score <= Decimal::ZERO || !chosen_chunks.insert(candidate.source_chunk_id) {
            continue;
        }
        let next_bytes = chosen_bytes + candidate.chunk_utf8.len() as u64;
        if next_bytes <= policy.max_total_bytes {
            chosen_bytes = next_bytes;
            chosen.push(candidate);
        }
    }
    chosen
}

fn require_unique_selected_versions(
    selected_versions: &[Uuid],
) -> Result<(), KnowledgeRetrievalError> {
    let selected_version_ids = selected_versions.iter().copied().collect::<HashSet<_>>();
    if selected_version_ids.len() != selected_versions.len()
        || selected_version_ids.contains(&Uuid::nil())
    {
        return Err(KnowledgeRetrievalError::InvalidRequest(
            "selected versions must be unique, non-nil UUIDs".into(),
        ));
    }
    Ok(())
}

/// Current active versions of one workspace kind. An empty selection is every
/// current version. SQL drops a chunk larger than `max_chunk_bytes`.
async fn load_lexical_rows(
    pool: &PgPool,
    workspace_kind: &str,
    selected_versions: &[Uuid],
    max_chunk_bytes: u32,
) -> Result<Vec<sqlx::postgres::PgRow>, KnowledgeRetrievalError> {
    sqlx::query(concat!(
        "SELECT c.id AS source_chunk_id,c.content,d.id AS document_id,d.file_name,
                p.id AS product_id,pv.id AS product_version_id,w.kind AS workspace_kind
           FROM knowledge_workspaces w
           JOIN knowledge_products p ON p.workspace_id=w.id
           JOIN knowledge_product_versions pv ON pv.product_id=p.id AND p.current_version_id=pv.id
           LEFT JOIN knowledge_documents d ON d.product_version_id=pv.id
            AND ",
        live_enabled_document_sql!(),
        "
           LEFT JOIN knowledge_chunks c ON c.document_id=d.id AND c.product_version_id=pv.id AND c.generation=d.active_generation
            AND octet_length(convert_to(c.content,'UTF8')) <= $3
          WHERE w.kind=$1 AND pv.status='active' AND pv.deleted_at IS NULL
            AND ",
        workspace_product_kind_sql!(),
        "
            AND (cardinality($2::uuid[])=0 OR pv.id=ANY($2::uuid[]))
          ORDER BY p.id,pv.id,d.id,c.id"
    ))
    .bind(workspace_kind)
    .bind(selected_versions)
    .bind(i64::from(max_chunk_bytes))
    .fetch_all(pool)
    .await
    .map_err(|error| KnowledgeRetrievalError::Unavailable(error.to_string()))
}

/// Eligible versions plus scored chunks. A version with no chunk is still
/// eligible. A chunk missing its document projection is a broken query.
struct LexicalScope {
    eligible_versions: BTreeMap<(Uuid, Uuid), EligibleEvidenceVersionV1>,
    candidates: Vec<LexicalCandidate>,
}

/// The version on this row stays eligible even when the row has no chunk.
/// The first row wins. Its frozen display name is the version id.
fn remember_eligible_version(
    eligible_versions: &mut BTreeMap<(Uuid, Uuid), EligibleEvidenceVersionV1>,
    row: &sqlx::postgres::PgRow,
    workspace_kind: &str,
) -> (Uuid, Uuid) {
    let product_id = row.get::<Uuid, _>("product_id");
    let product_version_id = row.get::<Uuid, _>("product_version_id");
    eligible_versions
        .entry((product_id, product_version_id))
        .or_insert_with(|| EligibleEvidenceVersionV1 {
            product_id,
            product_version_id,
            workspace_kind: workspace_kind.to_string(),
            frozen_display_name: product_version_id.to_string(),
        });
    (product_id, product_version_id)
}

/// One chunk whose document projection is complete. No content still records
/// the version and yields `None`. Content without a document, chunk, or file
/// name is a broken query (`partial_message`).
struct RetrievedChunk {
    product_id: Uuid,
    product_version_id: Uuid,
    document_id: Uuid,
    source_chunk_id: Uuid,
    file_name: String,
    chunk_utf8: String,
}

fn retrieved_chunk(
    row: &sqlx::postgres::PgRow,
    eligible_versions: &mut BTreeMap<(Uuid, Uuid), EligibleEvidenceVersionV1>,
    workspace_kind: &str,
    partial_message: &str,
) -> Result<Option<RetrievedChunk>, KnowledgeRetrievalError> {
    let (product_id, product_version_id) =
        remember_eligible_version(eligible_versions, row, workspace_kind);
    let Some(chunk_utf8) = row.get::<Option<String>, _>("content") else {
        return Ok(None);
    };
    let (Some(document_id), Some(source_chunk_id), Some(file_name)) = (
        row.get::<Option<Uuid>, _>("document_id"),
        row.get::<Option<Uuid>, _>("source_chunk_id"),
        row.get::<Option<String>, _>("file_name"),
    ) else {
        return Err(KnowledgeRetrievalError::Unavailable(partial_message.into()));
    };
    Ok(Some(RetrievedChunk {
        product_id,
        product_version_id,
        document_id,
        source_chunk_id,
        file_name,
        chunk_utf8,
    }))
}

fn fold_lexical_candidates(
    rows: Vec<sqlx::postgres::PgRow>,
    workspace_kind: &str,
    requirement_text: &str,
) -> Result<LexicalScope, KnowledgeRetrievalError> {
    let mut candidates = Vec::new();
    let mut eligible_versions = BTreeMap::new();
    for row in rows {
        let Some(chunk) = retrieved_chunk(
            &row,
            &mut eligible_versions,
            workspace_kind,
            "retrieval query returned a partial hit projection",
        )?
        else {
            continue;
        };
        candidates.push(LexicalCandidate {
            score: lexical_score(requirement_text, &chunk.chunk_utf8),
            product_id: chunk.product_id,
            product_version_id: chunk.product_version_id,
            document_id: chunk.document_id,
            source_chunk_id: chunk.source_chunk_id,
            file_name: chunk.file_name,
            chunk_utf8: chunk.chunk_utf8,
        });
    }
    Ok(LexicalScope {
        eligible_versions,
        candidates,
    })
}

/// A non-empty selection must be exactly the eligible set, not a subset.
fn require_exact_selected_scope(
    selected_versions: &[Uuid],
    eligible_versions: &BTreeMap<(Uuid, Uuid), EligibleEvidenceVersionV1>,
) -> Result<(), KnowledgeRetrievalError> {
    let selected_version_ids = selected_versions.iter().copied().collect::<HashSet<_>>();
    if !selected_version_ids.is_empty()
        && eligible_versions
            .values()
            .map(|version| version.product_version_id)
            .collect::<HashSet<_>>()
            != selected_version_ids
    {
        return Err(KnowledgeRetrievalError::InvalidRequest(
            "selected versions are not the exact current eligible workspace scope".into(),
        ));
    }
    Ok(())
}

/// Ranks are 1-based and follow the order `take_lexical_hits` already chose.
fn lexical_evidence_hits(
    chosen: Vec<LexicalCandidate>,
    workspace_kind: &str,
    contract_version: &str,
) -> Vec<KnowledgeEvidenceHitV1> {
    let mut hits = Vec::new();
    for candidate in chosen {
        let chunk_byte_length = candidate.chunk_utf8.len() as u64;
        let chunk_sha256 = hex::encode(Sha256::digest(candidate.chunk_utf8.as_bytes()));
        hits.push(KnowledgeEvidenceHitV1 {
            schema_version: KNOWLEDGE_EVIDENCE_SCHEMA_V1,
            document_id: candidate.document_id,
            source_chunk_id: candidate.source_chunk_id,
            product_id: candidate.product_id,
            product_version_id: candidate.product_version_id,
            workspace_kind: workspace_kind.to_string(),
            frozen_document_display_name: candidate.file_name,
            chunk_utf8: candidate.chunk_utf8,
            chunk_sha256,
            chunk_byte_length,
            quote_start_offset: 0,
            quote_end_offset: chunk_byte_length,
            offset_unit: UTF8_BYTE_OFFSET_UNIT.to_string(),
            retrieval_rank: hits.len() as u32 + 1,
            retrieval_raw_score: fixed_six(candidate.score),
            retrieval_contract_version: contract_version.to_string(),
        });
    }
    hits
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExactCandidateV2 {
    document_id: Uuid,
    source_chunk_id: Uuid,
    product_id: Uuid,
    product_version_id: Uuid,
    frozen_document_display_name: String,
    chunk_utf8: String,
    source_type: KnowledgeSourceTypeV2,
}

impl ExactCandidateV2 {
    fn byte_length(&self) -> u64 {
        self.chunk_utf8.len() as u64
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ValidatedSemanticPolicyV2 {
    pub(crate) policy: RetrievalPolicyV2,
    pub(crate) revision: EmbeddingRevisionV2,
    pub(crate) credential_ref: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ExactSelectionV2 {
    hits: Vec<ExactCandidateV2>,
    exact_versions_truncated: u64,
    exact_hits_truncated: u64,
}

fn normalize_exact_v2(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn compare_primary_v2(left: &ExactCandidateV2, right: &ExactCandidateV2) -> std::cmp::Ordering {
    left.byte_length()
        .cmp(&right.byte_length())
        .then(left.document_id.cmp(&right.document_id))
        .then(left.source_chunk_id.cmp(&right.source_chunk_id))
}

fn compare_b_v2(left: &ExactCandidateV2, right: &ExactCandidateV2) -> std::cmp::Ordering {
    left.product_id
        .cmp(&right.product_id)
        .then(left.product_version_id.cmp(&right.product_version_id))
        .then_with(|| compare_primary_v2(left, right))
}

fn select_exact_prefix_v2(
    candidates: Vec<ExactCandidateV2>,
    policy: &RetrievalPolicyIdentityV1,
) -> Result<ExactSelectionV2, KnowledgeRetrievalError> {
    let total_exact_hits = candidates.len() as u64;
    let by_version = group_exact_candidates(candidates);
    let exact_versions_truncated = (by_version.len() as u64).saturating_sub(policy.max_hits as u64);
    let mut chosen = take_exact_primaries(&by_version, policy)?;
    fill_exact_remainder(&mut chosen, by_version, policy);
    Ok(ExactSelectionV2 {
        exact_hits_truncated: total_exact_hits.saturating_sub(chosen.hits.len() as u64),
        exact_versions_truncated,
        hits: chosen.hits,
    })
}

fn group_exact_candidates(
    candidates: Vec<ExactCandidateV2>,
) -> BTreeMap<(Uuid, Uuid), Vec<ExactCandidateV2>> {
    let mut by_version: BTreeMap<(Uuid, Uuid), Vec<ExactCandidateV2>> = BTreeMap::new();
    for candidate in candidates {
        by_version
            .entry((candidate.product_id, candidate.product_version_id))
            .or_default()
            .push(candidate);
    }
    for version_candidates in by_version.values_mut() {
        version_candidates.sort_by(compare_primary_v2);
    }
    by_version
}

struct ChosenExactPrefix {
    hits: Vec<ExactCandidateV2>,
    primary_ids: HashSet<Uuid>,
    chosen_bytes: u64,
}

/// Shortest chunk of each of the first `max_hits` versions, in product then
/// version id order. An oversized primary fails the request; it is not skipped.
fn take_exact_primaries(
    by_version: &BTreeMap<(Uuid, Uuid), Vec<ExactCandidateV2>>,
    policy: &RetrievalPolicyIdentityV1,
) -> Result<ChosenExactPrefix, KnowledgeRetrievalError> {
    let mut hits = Vec::new();
    let mut primary_ids = HashSet::new();
    let mut chosen_bytes = 0u64;
    for version_candidates in by_version.values().take(policy.max_hits as usize) {
        let primary = version_candidates
            .first()
            .expect("an exact-bearing version has a candidate");
        if primary.byte_length() > u64::from(policy.max_chunk_bytes) {
            return Err(KnowledgeRetrievalError::QuotaExceeded(format!(
                "exact primary chunk {} exceeds max_chunk_bytes",
                primary.source_chunk_id
            )));
        }
        chosen_bytes = chosen_bytes
            .checked_add(primary.byte_length())
            .ok_or_else(|| {
                KnowledgeRetrievalError::QuotaExceeded(
                    "exact primary prefix byte length overflow".into(),
                )
            })?;
        if chosen_bytes > policy.max_total_bytes {
            return Err(KnowledgeRetrievalError::QuotaExceeded(
                "exact primary prefix exceeds max_total_bytes".into(),
            ));
        }
        primary_ids.insert(primary.source_chunk_id);
        hits.push(primary.clone());
    }
    Ok(ChosenExactPrefix {
        hits,
        primary_ids,
        chosen_bytes,
    })
}

/// Later chunks fill leftover hit and byte room. A chunk that does not fit is
/// skipped, unlike an oversized primary.
fn fill_exact_remainder(
    chosen: &mut ChosenExactPrefix,
    by_version: BTreeMap<(Uuid, Uuid), Vec<ExactCandidateV2>>,
    policy: &RetrievalPolicyIdentityV1,
) {
    let mut remaining = by_version
        .into_values()
        .flatten()
        .filter(|candidate| !chosen.primary_ids.contains(&candidate.source_chunk_id))
        .collect::<Vec<_>>();
    remaining.sort_by(compare_b_v2);
    for candidate in remaining {
        if chosen.hits.len() >= policy.max_hits as usize
            || candidate.byte_length() > u64::from(policy.max_chunk_bytes)
        {
            continue;
        }
        let Some(next_bytes) = chosen.chosen_bytes.checked_add(candidate.byte_length()) else {
            continue;
        };
        if next_bytes > policy.max_total_bytes {
            continue;
        }
        chosen.chosen_bytes = next_bytes;
        chosen.hits.push(candidate);
    }
}

#[async_trait]
impl KnowledgeRetrievalPort for PostgresKnowledgeRetrievalAdapter {
    async fn retrieve_product_evidence(
        &self,
        request: ProductEvidenceRequestV1,
    ) -> Result<KnowledgeEvidenceBatchV1, KnowledgeRetrievalError> {
        if request.schema_version != KNOWLEDGE_EVIDENCE_SCHEMA_V1 {
            return Err(KnowledgeRetrievalError::InvalidRequest(
                "unsupported ProductEvidenceRequestV1 schema_version".into(),
            ));
        }
        self.retrieve(RetrievalQuery {
            workspace_kind: "product_line",
            requirement_identity_sha256: &request.requirement_identity_sha256,
            requirement_text: &request.requirement_text,
            selected_versions: &request.product_version_ids,
            policy: &request.retrieval_policy,
        })
        .await
    }

    async fn retrieve_company_evidence(
        &self,
        request: CompanyEvidenceRequestV1,
    ) -> Result<KnowledgeEvidenceBatchV1, KnowledgeRetrievalError> {
        if request.schema_version != KNOWLEDGE_EVIDENCE_SCHEMA_V1 {
            return Err(KnowledgeRetrievalError::InvalidRequest(
                "unsupported CompanyEvidenceRequestV1 schema_version".into(),
            ));
        }
        self.retrieve(RetrievalQuery {
            workspace_kind: "company",
            requirement_identity_sha256: &request.requirement_identity_sha256,
            requirement_text: &request.requirement_text,
            selected_versions: &request.library_version_ids,
            policy: &request.retrieval_policy,
        })
        .await
    }
}

impl PostgresKnowledgeRetrievalAdapter {
    async fn retrieve_v2(
        &self,
        query: RetrievalQueryV2<'_>,
    ) -> Result<KnowledgeEvidenceBatchV3, KnowledgeRetrievalError> {
        let RetrievalQueryV2 {
            workspace_kind,
            request_schema_version,
            requirement_identity_sha256,
            requirement_text,
            selected_versions,
            policy,
            frozen,
        } = query;
        validate_request_v2(
            request_schema_version,
            requirement_identity_sha256,
            requirement_text,
            selected_versions,
            policy,
        )?;
        let validated_policy = self.validate_supported_policy_v2(policy).await?;
        if let Some(frozen) = frozen {
            reject_frozen_policy_embedding(&validated_policy, frozen)?;
        }
        let mut tx = begin_repeatable_read(&self.pool).await?;
        semantic_v2::lock_supported_policy_in_snapshot(&mut tx, policy, &validated_policy).await?;
        // Lock and validate the canonical rerank identity even when C is empty.
        // Empty C still performs no credential lookup and no provider request.
        let (rerank_revision, rerank_credential_ref) =
            lock_rerank_revision_v2(&mut tx, &validated_policy.policy).await?;
        if let Some(frozen) = frozen {
            reject_frozen_rerank(&rerank_revision, &rerank_credential_ref, frozen)?;
        }

        let scope = Self::load_exact_scope(
            &mut tx,
            ExactScope {
                workspace_kind,
                selected_versions,
                requirement_text,
            },
        )
        .await?;
        let selection = select_exact_prefix_v2(scope.candidates, policy)?;
        let exact_versions_truncated = selection.exact_versions_truncated;
        let exact_hits_truncated = selection.exact_hits_truncated;
        let mut hits: Vec<KnowledgeEvidenceHitV3> = selection
            .hits
            .into_iter()
            .enumerate()
            .map(|(index, candidate)| exact_candidate_hit_v2(candidate, workspace_kind, index))
            .collect();
        let exact_prefix_hit_count = u32::try_from(hits.len()).map_err(|_| {
            KnowledgeRetrievalError::InvalidHit(
                "v2 exact prefix length cannot be represented".into(),
            )
        })?;
        let semantic_hits_truncated = self
            .recall_semantic_tail(
                &mut tx,
                SemanticRecall {
                    workspace_kind,
                    requirement_text,
                    selected_versions,
                    policy,
                    validated_policy: &validated_policy,
                    rerank_revision: &rerank_revision,
                    rerank_credential_ref: &rerank_credential_ref,
                    has_eligible_versions: !scope.eligible_versions.is_empty(),
                },
                &mut hits,
            )
            .await?;

        hydrate_evidence_media_v3(&mut tx, &mut hits).await?;
        let batch = KnowledgeEvidenceBatchV3 {
            schema_version: KNOWLEDGE_EVIDENCE_SCHEMA_V3,
            eligible_versions: scope.eligible_versions.into_values().collect(),
            hits,
            exact_prefix_hit_count,
            exact_versions_truncated,
            exact_hits_truncated,
            semantic_hits_truncated,
        };
        validate_evidence_batch_v3(workspace_kind, &batch, policy)?;
        tx.commit().await.map_err(database_unavailable)?;
        Ok(batch)
    }

    async fn load_exact_scope(
        tx: &mut Transaction<'_, Postgres>,
        scope: ExactScope<'_>,
    ) -> Result<ExactScopeRows, KnowledgeRetrievalError> {
        let ExactScope {
            workspace_kind,
            selected_versions,
            requirement_text,
        } = scope;
        let rows = sqlx::query(concat!(
            "SELECT c.id AS source_chunk_id,c.content,c.chunk_type,
                    d.id AS document_id,d.file_name,
                    p.id AS product_id,pv.id AS product_version_id,w.kind AS workspace_kind
               FROM knowledge_workspaces w
               JOIN knowledge_products p ON p.workspace_id=w.id
               JOIN knowledge_product_versions pv ON pv.product_id=p.id
               LEFT JOIN knowledge_documents d ON d.product_version_id=pv.id
                AND ",
            live_enabled_document_sql!(),
            "
               LEFT JOIN knowledge_chunks c ON c.document_id=d.id AND c.product_version_id=pv.id AND c.generation=d.active_generation
                AND c.chunk_type=ANY($3::text[])
                AND (c.chunk_type<>'image_ocr' OR EXISTS (SELECT 1 FROM knowledge_image_chunk_links mapping WHERE mapping.chunk_id=c.id))
              WHERE w.kind=$1
                AND ",
            workspace_product_kind_sql!(),
            "
                AND pv.id=ANY($2::uuid[])
              ORDER BY p.id,pv.id,d.id,c.id"
        ))
        .bind(workspace_kind)
        .bind(selected_versions)
        .bind(RETRIEVAL_TRUSTED_SOURCE_TYPES_V2)
        .fetch_all(&mut **tx)
        .await
        .map_err(database_unavailable)?;

        let folded = fold_exact_scope_rows(rows, workspace_kind, requirement_text)?;
        require_exact_selected_scope(selected_versions, &folded.eligible_versions)?;
        Ok(folded)
    }

    async fn validate_supported_policy_v2(
        &self,
        policy: &RetrievalPolicyIdentityV1,
    ) -> Result<ValidatedSemanticPolicyV2, KnowledgeRetrievalError> {
        let row = sqlx::query(
            "SELECT policy.canonical_policy_payload,policy.embedding_revision_sha256,
                    policy.rerank_revision_sha256,
                    policy.contract_version,policy.max_hits,policy.max_chunk_bytes,
                    policy.max_total_bytes,policy.support_state,
                    revision.revision_sha256 AS registered_revision_sha256,
                    revision.canonical_revision_payload,revision.schema_version,
                    revision.provider_protocol_version,revision.provider_model_identifier,
                    revision.provider_model_revision_sha256,revision.endpoint_config_sha256,
                    revision.endpoint_identity,revision.dimension,revision.request_config_sha256,
                    revision.output_normalization_version,revision.credential_ref,
                    revision.support_state AS embedding_support_state,
                    reranker.canonical_revision_payload AS rerank_payload,
                    reranker.credential_ref AS rerank_credential_ref,
                    reranker.support_state AS rerank_support_state
               FROM knowledge_retrieval_policies policy
               JOIN knowledge_embedding_revisions revision
                 ON revision.revision_sha256=policy.embedding_revision_sha256
               JOIN knowledge_rerank_revisions reranker
                 ON reranker.revision_sha256=policy.rerank_revision_sha256
              WHERE policy.policy_sha256=$1",
        )
        .bind(&policy.policy_sha256)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| KnowledgeRetrievalError::Unavailable(error.to_string()))?;
        let Some(row) = row else {
            return Err(KnowledgeRetrievalError::PolicyRevoked(
                "frozen knowledge-evidence-v2 policy is unavailable or revoked".into(),
            ));
        };
        ensure_policy_support_and_quotas(&row, policy)?;
        let revision = embedding_revision_matching_row(&row)?;
        let artifact = policy_and_rerank_matching_row(&row, policy)?;
        Ok(ValidatedSemanticPolicyV2 {
            policy: artifact,
            revision,
            credential_ref: row.get("credential_ref"),
        })
    }

    async fn recall_semantic_tail(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        recall: SemanticRecall<'_>,
        hits: &mut Vec<KnowledgeEvidenceHitV3>,
    ) -> Result<u64, KnowledgeRetrievalError> {
        if !recall.has_eligible_versions || hits.len() >= recall.policy.max_hits as usize {
            return Ok(0);
        }
        let Some(runtime) = &self.semantic_runtime_v2 else {
            if self.allow_exact_only_v2_contract_tests {
                return Ok(0);
            }
            return Err(KnowledgeRetrievalError::InvalidRequest(
                "complete knowledge-evidence-v2 semantic runtime is not configured".into(),
            ));
        };
        let query_embedding = runtime
            .embedding
            .embed(recall.requirement_text, recall.validated_policy)
            .await?;
        semantic_v2::validate_query_embedding(&query_embedding, &recall.validated_policy.policy)?;
        let candidates = semantic_v2::recall_in_snapshot(
            tx,
            recall.workspace_kind,
            recall.selected_versions,
            recall.requirement_text,
            &recall.validated_policy.policy,
            &query_embedding,
        )
        .await?;
        if candidates.is_empty() {
            return Ok(0);
        }
        let reranked = runtime
            .rerank
            .rerank(
                recall.requirement_text,
                candidates,
                &recall.validated_policy.policy,
                recall.rerank_revision,
                recall.rerank_credential_ref,
            )
            .await?;
        Ok(append_semantic_tail_v2(
            hits,
            reranked,
            recall.workspace_kind,
            recall.policy,
        ))
    }
}

fn reject_frozen_policy_embedding(
    validated: &ValidatedSemanticPolicyV2,
    frozen: &FrozenRetrievalPolicyIdentityV1,
) -> Result<(), KnowledgeRetrievalError> {
    if validated.policy.canonical_bytes().ok().as_deref()
        != Some(frozen.canonical_policy_utf8.as_bytes())
        || validated.revision.canonical_bytes().ok().as_deref()
            != Some(frozen.canonical_embedding_revision_utf8.as_bytes())
        || validated.credential_ref != frozen.embedding_credential_ref
    {
        return Err(KnowledgeRetrievalError::DigestMismatch(
            "frozen policy/embedding registry bytes or credential sidecar differ".into(),
        ));
    }
    Ok(())
}

fn reject_frozen_rerank(
    revision: &RerankRevisionV2,
    credential_ref: &str,
    frozen: &FrozenRetrievalPolicyIdentityV1,
) -> Result<(), KnowledgeRetrievalError> {
    if revision.canonical_bytes().ok().as_deref()
        != Some(frozen.canonical_rerank_revision_utf8.as_bytes())
        || credential_ref != frozen.rerank_credential_ref
    {
        return Err(KnowledgeRetrievalError::DigestMismatch(
            "frozen rerank registry bytes or credential sidecar differ".into(),
        ));
    }
    Ok(())
}

async fn begin_repeatable_read(
    pool: &PgPool,
) -> Result<Transaction<'_, Postgres>, KnowledgeRetrievalError> {
    let mut tx = pool.begin().await.map_err(database_unavailable)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx)
        .await
        .map_err(database_unavailable)?;
    Ok(tx)
}

/// Live rows for the exact prefix. Semantic recall reads this same snapshot later.
struct ExactScope<'a> {
    workspace_kind: &'a str,
    selected_versions: &'a [Uuid],
    requirement_text: &'a str,
}

struct ExactScopeRows {
    eligible_versions: BTreeMap<(Uuid, Uuid), EligibleEvidenceVersionV1>,
    candidates: Vec<ExactCandidateV2>,
}

/// Eligible versions plus chunks whose normalized text contains the requirement.
/// A version with no matching chunk is still eligible. A partial document
/// projection, or a source type outside the trusted set, is a broken query.
fn fold_exact_scope_rows(
    rows: Vec<sqlx::postgres::PgRow>,
    workspace_kind: &str,
    requirement_text: &str,
) -> Result<ExactScopeRows, KnowledgeRetrievalError> {
    let normalized_requirement = normalize_exact_v2(requirement_text);
    let mut eligible_versions = BTreeMap::new();
    let mut candidates = Vec::new();
    for row in rows {
        let Some(chunk) = retrieved_chunk(
            &row,
            &mut eligible_versions,
            workspace_kind,
            "v2 retrieval query returned a partial hit projection",
        )?
        else {
            continue;
        };
        let Some(chunk_type) = row.get::<Option<String>, _>("chunk_type") else {
            return Err(KnowledgeRetrievalError::Unavailable(
                "v2 retrieval query returned a partial hit projection".into(),
            ));
        };
        if !normalize_exact_v2(&chunk.chunk_utf8).contains(&normalized_requirement) {
            continue;
        }
        let source_type = match chunk_type.as_str() {
            "text" => KnowledgeSourceTypeV2::Text,
            "parent_text" => KnowledgeSourceTypeV2::ParentText,
            "image_ocr" => KnowledgeSourceTypeV2::ImageOcr,
            _ => {
                return Err(KnowledgeRetrievalError::Unavailable(
                    "v2 retrieval query returned an untrusted source type".into(),
                ));
            }
        };
        candidates.push(ExactCandidateV2 {
            document_id: chunk.document_id,
            source_chunk_id: chunk.source_chunk_id,
            product_id: chunk.product_id,
            product_version_id: chunk.product_version_id,
            frozen_document_display_name: chunk.file_name,
            chunk_utf8: chunk.chunk_utf8,
            source_type,
        });
    }
    Ok(ExactScopeRows {
        eligible_versions,
        candidates,
    })
}

struct SemanticRecall<'a> {
    workspace_kind: &'a str,
    requirement_text: &'a str,
    selected_versions: &'a [Uuid],
    policy: &'a RetrievalPolicyIdentityV1,
    validated_policy: &'a ValidatedSemanticPolicyV2,
    rerank_revision: &'a RerankRevisionV2,
    rerank_credential_ref: &'a str,
    has_eligible_versions: bool,
}

fn ensure_policy_support_and_quotas(
    row: &sqlx::postgres::PgRow,
    policy: &RetrievalPolicyIdentityV1,
) -> Result<(), KnowledgeRetrievalError> {
    let contract_version = row.get::<String, _>("contract_version");
    let max_hits = row.get::<i64, _>("max_hits");
    let max_chunk_bytes = row.get::<i64, _>("max_chunk_bytes");
    let max_total_bytes = row.get::<i64, _>("max_total_bytes");
    let support_state = row
        .try_get::<crate::SupportState, _>("support_state")
        .map_err(database_unavailable)?;
    if support_state != crate::SupportState::Supported
        || row
            .try_get::<crate::SupportState, _>("embedding_support_state")
            .map_err(database_unavailable)?
            != crate::SupportState::Supported
        || row
            .try_get::<crate::SupportState, _>("rerank_support_state")
            .map_err(database_unavailable)?
            != crate::SupportState::Supported
    {
        return Err(KnowledgeRetrievalError::PolicyRevoked(
            "frozen knowledge-evidence-v2 policy or model revision is revoked".into(),
        ));
    }
    if contract_version != policy.contract_version
        || max_hits != i64::from(policy.max_hits)
        || max_chunk_bytes != i64::from(policy.max_chunk_bytes)
        || u64::try_from(max_total_bytes).ok() != Some(policy.max_total_bytes)
    {
        return Err(KnowledgeRetrievalError::DigestMismatch(
            "frozen knowledge-evidence-v2 policy sidecars differ".into(),
        ));
    }
    Ok(())
}

fn embedding_revision_matching_row(
    row: &sqlx::postgres::PgRow,
) -> Result<EmbeddingRevisionV2, KnowledgeRetrievalError> {
    let embedding_revision_sha256 = row.get::<String, _>("embedding_revision_sha256");
    let canonical_revision_payload = row.get::<Vec<u8>, _>("canonical_revision_payload");
    let registered_revision_sha256 = row.get::<String, _>("registered_revision_sha256");
    let revision = serde_json::from_slice::<EmbeddingRevisionV2>(&canonical_revision_payload)
        .map_err(|error| {
            KnowledgeRetrievalError::DigestMismatch(format!(
                "invalid frozen embedding revision artifact: {error}"
            ))
        })?;
    revision.validate().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!(
            "invalid frozen embedding revision artifact: {error}"
        ))
    })?;
    let canonical_revision_bytes = revision.canonical_bytes().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!(
            "invalid frozen embedding revision artifact: {error}"
        ))
    })?;
    let revision_digest = revision.sha256().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!(
            "invalid frozen embedding revision identity: {error}"
        ))
    })?;
    if canonical_revision_bytes != canonical_revision_payload
        || revision_digest != registered_revision_sha256
        || revision_digest != embedding_revision_sha256
        || i16::try_from(revision.schema_version).ok() != Some(row.get::<i16, _>("schema_version"))
        || revision.provider_protocol_version != row.get::<String, _>("provider_protocol_version")
        || revision.provider_model_identifier != row.get::<String, _>("provider_model_identifier")
        || revision.provider_model_revision_sha256
            != row.get::<String, _>("provider_model_revision_sha256")
        || revision.endpoint_config_sha256 != row.get::<String, _>("endpoint_config_sha256")
        || revision.endpoint_identity != row.get::<String, _>("endpoint_identity")
        || i32::try_from(revision.dimension).ok() != Some(row.get::<i32, _>("dimension"))
        || revision.request_config_sha256 != row.get::<String, _>("request_config_sha256")
        || revision.output_normalization_version
            != row.get::<String, _>("output_normalization_version")
    {
        return Err(KnowledgeRetrievalError::DigestMismatch(
            "frozen embedding revision bytes or sidecars differ".into(),
        ));
    }
    Ok(revision)
}

fn policy_and_rerank_matching_row(
    row: &sqlx::postgres::PgRow,
    policy: &RetrievalPolicyIdentityV1,
) -> Result<RetrievalPolicyV2, KnowledgeRetrievalError> {
    let canonical_policy_payload = row.get::<Vec<u8>, _>("canonical_policy_payload");
    let embedding_revision_sha256 = row.get::<String, _>("embedding_revision_sha256");
    let artifact = serde_json::from_slice::<RetrievalPolicyV2>(&canonical_policy_payload).map_err(
        |error| {
            KnowledgeRetrievalError::DigestMismatch(format!(
                "invalid frozen retrieval policy artifact: {error}"
            ))
        },
    )?;
    artifact.validate().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!(
            "invalid frozen retrieval policy artifact: {error}"
        ))
    })?;
    let canonical_bytes = artifact.canonical_bytes().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!(
            "invalid frozen retrieval policy artifact: {error}"
        ))
    })?;
    let rerank_revision_sha256 = row.get::<String, _>("rerank_revision_sha256");
    let rerank_payload = row.get::<Vec<u8>, _>("rerank_payload");
    let rerank_revision =
        serde_json::from_slice::<RerankRevisionV2>(&rerank_payload).map_err(|error| {
            KnowledgeRetrievalError::DigestMismatch(format!(
                "invalid frozen rerank revision artifact: {error}"
            ))
        })?;
    rerank_revision.validate().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!(
            "invalid frozen rerank revision artifact: {error}"
        ))
    })?;
    if canonical_bytes != canonical_policy_payload
        || embedding_revision_sha256 != artifact.embedding.model_revision_sha256
        || rerank_revision_sha256 != artifact.rerank.revision_sha256
        || rerank_revision.canonical_bytes().ok().as_deref() != Some(rerank_payload.as_slice())
        || !rerank_revision.matches_rerank_policy(&artifact.rerank)
    {
        return Err(KnowledgeRetrievalError::DigestMismatch(
            "frozen policy/rerank bytes or sidecars differ".into(),
        ));
    }
    let artifact_identity = artifact.request_identity().map_err(|error| {
        KnowledgeRetrievalError::DigestMismatch(format!("invalid frozen policy identity: {error}"))
    })?;
    if artifact_identity != *policy {
        return Err(KnowledgeRetrievalError::DigestMismatch(
            "frozen policy identity differs from registry artifact".into(),
        ));
    }
    Ok(artifact)
}

/// Product-line or company evidence request. Product-line selects
/// `product_version_ids`; company selects `library_version_ids`.
struct EvidenceScopeRequest<'a> {
    workspace: EvidenceWorkspace,
    request_schema_version: u16,
    requirement_identity_sha256: &'a str,
    requirement_text: &'a str,
    selected_versions: &'a [Uuid],
    policy: &'a RetrievalPolicyIdentityV1,
}

#[derive(Clone, Copy)]
enum EvidenceWorkspace {
    ProductLine,
    Company,
}

impl EvidenceWorkspace {
    fn kind(self) -> &'static str {
        match self {
            Self::ProductLine => "product_line",
            Self::Company => "company",
        }
    }

    /// Versions recorded on a frozen identity for this workspace.
    fn frozen_versions(self, frozen: &FrozenRetrievalPolicyIdentityV1) -> &[Uuid] {
        match self {
            Self::ProductLine => &frozen.product_version_ids,
            Self::Company => &frozen.library_version_ids,
        }
    }
}

fn evidence_scope_request(scope: &KnowledgeEvidenceScopeV2) -> EvidenceScopeRequest<'_> {
    match scope {
        KnowledgeEvidenceScopeV2::ProductLine(request) => EvidenceScopeRequest {
            workspace: EvidenceWorkspace::ProductLine,
            request_schema_version: request.schema_version,
            requirement_identity_sha256: &request.requirement_identity_sha256,
            requirement_text: &request.requirement_text,
            selected_versions: &request.product_version_ids,
            policy: &request.retrieval_policy,
        },
        KnowledgeEvidenceScopeV2::Company(request) => EvidenceScopeRequest {
            workspace: EvidenceWorkspace::Company,
            request_schema_version: request.schema_version,
            requirement_identity_sha256: &request.requirement_identity_sha256,
            requirement_text: &request.requirement_text,
            selected_versions: &request.library_version_ids,
            policy: &request.retrieval_policy,
        },
    }
}

fn retrieval_query_v2<'a>(
    request: &EvidenceScopeRequest<'a>,
    policy: &'a RetrievalPolicyIdentityV1,
    frozen: Option<&'a FrozenRetrievalPolicyIdentityV1>,
) -> RetrievalQueryV2<'a> {
    RetrievalQueryV2 {
        workspace_kind: request.workspace.kind(),
        request_schema_version: request.request_schema_version,
        requirement_identity_sha256: request.requirement_identity_sha256,
        requirement_text: request.requirement_text,
        selected_versions: request.selected_versions,
        policy,
        frozen,
    }
}

#[async_trait]
impl KnowledgeRetrievalPortV3 for PostgresKnowledgeRetrievalAdapter {
    async fn retrieve_evidence_v3(
        &self,
        scope: KnowledgeEvidenceScopeV2,
    ) -> Result<KnowledgeEvidenceBatchV3, KnowledgeRetrievalError> {
        let request = evidence_scope_request(&scope);
        self.retrieve_v2(retrieval_query_v2(&request, request.policy, None))
            .await
    }
}

impl PostgresKnowledgeRetrievalAdapter {
    pub async fn retrieve_frozen_evidence_v3(
        &self,
        frozen: &crate::knowledge_retrieval::FrozenRetrievalPolicyIdentityV1,
        scope: KnowledgeEvidenceScopeV2,
    ) -> Result<KnowledgeEvidenceBatchV3, KnowledgeRetrievalError> {
        let (canonical, _) = frozen
            .canonical_bytes_and_sha256()
            .map_err(KnowledgeRetrievalError::DigestMismatch)?;
        let parsed: crate::knowledge_retrieval::FrozenRetrievalPolicyIdentityV1 =
            serde_json::from_slice(&canonical)
                .map_err(|error| KnowledgeRetrievalError::DigestMismatch(error.to_string()))?;
        if parsed != *frozen {
            return Err(KnowledgeRetrievalError::DigestMismatch(
                "frozen retrieval identity is not canonical".into(),
            ));
        }
        let policy = frozen.validate().map_err(|message| {
            if message.starts_with("CONTENT_RETRIEVAL_DIGEST_MISMATCH:") {
                KnowledgeRetrievalError::DigestMismatch(message)
            } else {
                KnowledgeRetrievalError::InvalidRequest(message)
            }
        })?;
        let request = evidence_scope_request(&scope);
        if request.selected_versions != request.workspace.frozen_versions(frozen)
            || request.policy != &policy
        {
            return Err(KnowledgeRetrievalError::DigestMismatch(
                "retrieval request differs from frozen scope or policy".into(),
            ));
        }
        self.retrieve_v2(retrieval_query_v2(&request, &policy, Some(frozen)))
            .await
    }
}

pub async fn latest_supported_retrieval_policy_v2(
    pool: &PgPool,
) -> Result<Option<RetrievalPolicyIdentityV1>, KnowledgeRetrievalError> {
    let row = sqlx::query(
        "SELECT policy_sha256,contract_version,max_hits,max_chunk_bytes,max_total_bytes
        FROM knowledge_retrieval_policies WHERE support_state='supported'
        ORDER BY created_at DESC,policy_sha256 LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(database_unavailable)?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(RetrievalPolicyIdentityV1 {
        contract_version: row.get("contract_version"),
        policy_sha256: row.get("policy_sha256"),
        max_hits: u32::try_from(row.get::<i64, _>("max_hits")).map_err(|_| {
            KnowledgeRetrievalError::InvalidRequest("policy max_hits out of range".into())
        })?,
        max_chunk_bytes: u32::try_from(row.get::<i64, _>("max_chunk_bytes")).map_err(|_| {
            KnowledgeRetrievalError::InvalidRequest("policy max_chunk_bytes out of range".into())
        })?,
        max_total_bytes: u64::try_from(row.get::<i64, _>("max_total_bytes")).map_err(|_| {
            KnowledgeRetrievalError::InvalidRequest("policy max_total_bytes out of range".into())
        })?,
    }))
}

/// Row identity and score. Exact and semantic hits share one V3 envelope.
struct EvidenceHitSource {
    document_id: Uuid,
    source_chunk_id: Uuid,
    product_id: Uuid,
    product_version_id: Uuid,
    frozen_document_display_name: String,
    chunk_sha256: String,
    chunk_utf8: String,
    chunk_byte_length: u64,
    retrieval_raw_score: String,
    pre_rerank_rrf_rank: Option<u32>,
    source_type: KnowledgeSourceTypeV2,
}

/// The quote is the whole chunk. Rank is 1-based in the caller's order.
fn evidence_hit_v3(
    workspace_kind: &str,
    index: usize,
    source: EvidenceHitSource,
) -> KnowledgeEvidenceHitV3 {
    KnowledgeEvidenceHitV3 {
        schema_version: KNOWLEDGE_EVIDENCE_SCHEMA_V3,
        document_id: source.document_id,
        source_chunk_id: source.source_chunk_id,
        product_id: source.product_id,
        product_version_id: source.product_version_id,
        workspace_kind: workspace_kind.to_string(),
        frozen_document_display_name: source.frozen_document_display_name,
        chunk_sha256: source.chunk_sha256,
        chunk_utf8: source.chunk_utf8,
        chunk_byte_length: source.chunk_byte_length,
        quote_start_offset: 0,
        quote_end_offset: source.chunk_byte_length,
        offset_unit: UTF8_BYTE_OFFSET_UNIT.to_string(),
        retrieval_rank: index as u32 + 1,
        retrieval_raw_score: source.retrieval_raw_score,
        pre_rerank_rrf_rank: source.pre_rerank_rrf_rank,
        retrieval_contract_version: KNOWLEDGE_EVIDENCE_CONTRACT_V2.into(),
        source_type: source.source_type,
        media: None,
    }
}

fn exact_candidate_hit_v2(
    candidate: ExactCandidateV2,
    workspace_kind: &str,
    index: usize,
) -> KnowledgeEvidenceHitV3 {
    let chunk_byte_length = candidate.byte_length();
    evidence_hit_v3(
        workspace_kind,
        index,
        EvidenceHitSource {
            document_id: candidate.document_id,
            source_chunk_id: candidate.source_chunk_id,
            product_id: candidate.product_id,
            product_version_id: candidate.product_version_id,
            frozen_document_display_name: candidate.frozen_document_display_name,
            chunk_sha256: hex::encode(Sha256::digest(candidate.chunk_utf8.as_bytes())),
            chunk_utf8: candidate.chunk_utf8,
            chunk_byte_length,
            retrieval_raw_score: "1.000000".into(),
            pre_rerank_rrf_rank: None,
            source_type: candidate.source_type,
        },
    )
}

fn append_semantic_tail_v2(
    hits: &mut Vec<KnowledgeEvidenceHitV3>,
    reranked: Vec<rerank_v2::RerankedSemanticCandidateV2>,
    workspace_kind: &str,
    policy: &RetrievalPolicyIdentityV1,
) -> u64 {
    let mut truncated = 0u64;
    let mut total_bytes = hits.iter().map(|hit| hit.chunk_byte_length).sum::<u64>();
    for reranked_candidate in reranked {
        let candidate = &reranked_candidate.candidate;
        let eligible = hits.len() < policy.max_hits as usize
            && candidate.chunk_byte_length <= u64::from(policy.max_chunk_bytes)
            && total_bytes
                .checked_add(candidate.chunk_byte_length)
                .is_some_and(|required| required <= policy.max_total_bytes);
        if !eligible {
            truncated = truncated.saturating_add(1);
            continue;
        }
        total_bytes += candidate.chunk_byte_length;
        hits.push(semantic_candidate_hit_v2(
            reranked_candidate,
            workspace_kind,
            hits.len(),
        ));
    }
    truncated
}

fn semantic_candidate_hit_v2(
    reranked: rerank_v2::RerankedSemanticCandidateV2,
    workspace_kind: &str,
    index: usize,
) -> KnowledgeEvidenceHitV3 {
    let score = reranked.fixed_score();
    let candidate = reranked.candidate;
    evidence_hit_v3(
        workspace_kind,
        index,
        EvidenceHitSource {
            document_id: candidate.document_id,
            source_chunk_id: candidate.source_chunk_id,
            product_id: candidate.product_id,
            product_version_id: candidate.product_version_id,
            frozen_document_display_name: candidate.frozen_document_display_name,
            chunk_sha256: candidate.chunk_sha256,
            chunk_utf8: candidate.chunk_utf8,
            chunk_byte_length: candidate.chunk_byte_length,
            retrieval_raw_score: score,
            pre_rerank_rrf_rank: Some(candidate.pre_rerank_rrf_rank),
            source_type: candidate.source_type,
        },
    )
}

/// Image OCR media whose chunk link, artifact revision, and available-object
/// registry all name the same object. A mismatched row is not evidence.
const IMAGE_OCR_EVIDENCE_MEDIA_SQL: &str = "\
SELECT mapping.chunk_id,
       media.id AS image_artifact_revision_id,
       media.object_ref,
       media.content_sha256,
       media.media_type,
       media.width,
       media.height,
       media.page_ordinal,
       media.bounding_region
  FROM knowledge_image_chunk_links mapping
  JOIN knowledge_image_artifact_revisions media
    ON media.id = mapping.image_artifact_revision_id
   AND media.product_version_id = mapping.product_version_id
   AND media.document_id = mapping.document_id
   AND media.object_ref = mapping.object_ref
   AND media.content_sha256 = mapping.content_sha256
   AND media.media_type = mapping.media_type
   AND media.object_state = mapping.object_state
  JOIN platform_available_objects registry
    ON registry.object_ref = media.object_ref
   AND registry.content_sha256 = media.content_sha256
   AND registry.media_type = media.media_type
 WHERE mapping.chunk_id = ANY($1::uuid[])
   AND media.object_state = 'available'";

fn evidence_media_from_row(row: &sqlx::postgres::PgRow) -> (Uuid, KnowledgeEvidenceMediaV1) {
    (
        row.get("chunk_id"),
        KnowledgeEvidenceMediaV1 {
            image_artifact_revision_id: row.get("image_artifact_revision_id"),
            object_ref: row.get("object_ref"),
            sha256: row.get("content_sha256"),
            media_type: row.get("media_type"),
            width: u32::try_from(row.get::<i32, _>("width")).unwrap_or_default(),
            height: u32::try_from(row.get::<i32, _>("height")).unwrap_or_default(),
            page_ordinal: row
                .get::<Option<i32>, _>("page_ordinal")
                .and_then(|value| u32::try_from(value).ok()),
            bounding_region: row.get("bounding_region"),
            frozen_document_display_name: String::new(),
        },
    )
}

fn attach_image_ocr_media(
    hit: &mut KnowledgeEvidenceHitV3,
    media: &HashMap<Uuid, KnowledgeEvidenceMediaV1>,
) -> Result<(), KnowledgeRetrievalError> {
    match hit.source_type {
        KnowledgeSourceTypeV2::ImageOcr => {
            let mut value = media.get(&hit.source_chunk_id).cloned().ok_or_else(|| {
                KnowledgeRetrievalError::Unavailable(
                    "image OCR hit lacks immutable media mapping".into(),
                )
            })?;
            value.frozen_document_display_name = hit.frozen_document_display_name.clone();
            hit.media = Some(value);
        }
        _ => hit.media = None,
    }
    Ok(())
}

async fn hydrate_evidence_media_v3(
    tx: &mut Transaction<'_, Postgres>,
    hits: &mut [KnowledgeEvidenceHitV3],
) -> Result<(), KnowledgeRetrievalError> {
    let ids = hits
        .iter()
        .filter(|hit| hit.source_type == KnowledgeSourceTypeV2::ImageOcr)
        .map(|hit| hit.source_chunk_id)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(());
    }
    let rows = sqlx::query(IMAGE_OCR_EVIDENCE_MEDIA_SQL)
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await
        .map_err(database_unavailable)?;
    let media = rows.iter().map(evidence_media_from_row).collect();
    for hit in hits.iter_mut() {
        attach_image_ocr_media(hit, &media)?;
    }
    Ok(())
}

async fn lock_rerank_revision_v2(
    tx: &mut Transaction<'_, Postgres>,
    policy: &RetrievalPolicyV2,
) -> Result<(RerankRevisionV2, String), KnowledgeRetrievalError> {
    let row = sqlx::query(
        "SELECT canonical_revision_payload,credential_ref
           FROM public.knowledge_rerank_revisions
          WHERE revision_sha256=$1 AND support_state='supported' FOR SHARE",
    )
    .bind(&policy.rerank.revision_sha256)
    .fetch_optional(&mut **tx)
    .await
    .map_err(database_unavailable)?
    .ok_or_else(|| {
        KnowledgeRetrievalError::InvalidRequest("unknown or revoked rerank revision v2".into())
    })?;
    let payload = row.get::<Vec<u8>, _>("canonical_revision_payload");
    let revision =
        serde_json::from_slice::<RerankRevisionV2>(&payload).map_err(invalid_rerank_artifact)?;
    revision.validate().map_err(invalid_rerank_artifact)?;
    if revision
        .canonical_bytes()
        .map_err(invalid_rerank_artifact)?
        != payload
        || !revision.matches_rerank_policy(&policy.rerank)
    {
        return Err(KnowledgeRetrievalError::InvalidRequest(
            "non-canonical or mismatched rerank revision v2 artifact".into(),
        ));
    }
    Ok((revision, row.get("credential_ref")))
}

fn invalid_rerank_artifact(error: impl std::fmt::Display) -> KnowledgeRetrievalError {
    KnowledgeRetrievalError::InvalidRequest(format!("invalid rerank revision v2 artifact: {error}"))
}

fn database_unavailable(error: sqlx::Error) -> KnowledgeRetrievalError {
    KnowledgeRetrievalError::Unavailable(error.to_string())
}

/// Zero is unset. A value above `max` exceeds that contract's cap.
fn outside_positive_cap(value: u64, max: u64) -> bool {
    value == 0 || value > max
}

fn v2_request_quota_invalid(policy: &RetrievalPolicyIdentityV1) -> bool {
    outside_positive_cap(u64::from(policy.max_hits), u64::from(V2_MAX_HITS))
        || outside_positive_cap(
            u64::from(policy.max_chunk_bytes),
            u64::from(V2_MAX_CHUNK_BYTES),
        )
        || outside_positive_cap(policy.max_total_bytes, V2_MAX_TOTAL_BYTES)
}

fn request_quota_invalid(max_hits: u32, max_chunk_bytes: u32, max_total_bytes: u64) -> bool {
    outside_positive_cap(u64::from(max_hits), u64::from(ABSOLUTE_MAX_HITS))
        || outside_positive_cap(
            u64::from(max_chunk_bytes),
            u64::from(ABSOLUTE_MAX_CHUNK_BYTES),
        )
        || outside_positive_cap(max_total_bytes, ABSOLUTE_MAX_TOTAL_BYTES)
}

/// An exact version list cannot repeat an id or use the nil uuid.
fn selected_versions_invalid(selected_versions: &[Uuid]) -> bool {
    let ids: HashSet<Uuid> = selected_versions.iter().copied().collect();
    ids.len() != selected_versions.len() || ids.contains(&Uuid::nil())
}

fn validate_request_v2(
    request_schema_version: u16,
    requirement_sha256: &str,
    requirement_text: &str,
    selected_versions: &[Uuid],
    policy: &RetrievalPolicyIdentityV1,
) -> Result<(), KnowledgeRetrievalError> {
    if request_schema_version != KNOWLEDGE_EVIDENCE_SCHEMA_V1
        || policy.contract_version != KNOWLEDGE_EVIDENCE_CONTRACT_V2
        || !is_sha256(requirement_sha256)
        || !is_sha256(&policy.policy_sha256)
        || normalize_exact_v2(requirement_text).is_empty()
        || v2_request_quota_invalid(policy)
        || selected_versions_invalid(selected_versions)
    {
        return Err(KnowledgeRetrievalError::InvalidRequest(
            "invalid v2 evidence scope, policy, or quota".into(),
        ));
    }
    Ok(())
}

fn validate_request(
    requirement_sha256: &str,
    requirement_text: &str,
    contract_version: &str,
    policy_sha256: &str,
    max_hits: u32,
    max_chunk_bytes: u32,
    max_total_bytes: u64,
) -> Result<(), KnowledgeRetrievalError> {
    if !is_sha256(requirement_sha256)
        || !is_sha256(policy_sha256)
        || requirement_text.trim().is_empty()
        || contract_version.is_empty()
        || request_quota_invalid(max_hits, max_chunk_bytes, max_total_bytes)
    {
        return Err(KnowledgeRetrievalError::InvalidRequest(
            "invalid evidence scope, policy, or quota".into(),
        ));
    }
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn fixed_six(value: Decimal) -> String {
    let mut value = value.round_dp_with_strategy(6, RoundingStrategy::MidpointNearestEven);
    value.rescale(6);
    format!("{value:.6}")
}

fn lexical_score(requirement: &str, content: &str) -> Decimal {
    let requirement = requirement.trim().to_lowercase();
    let content = content.to_lowercase();
    if requirement.is_empty() || content.is_empty() {
        return Decimal::ZERO;
    }
    if content.contains(&requirement) {
        return Decimal::ONE;
    }
    let required = lexical_terms(&requirement);
    if required.is_empty() {
        return Decimal::ZERO;
    }
    let available = lexical_terms(&content);
    let matched = required
        .iter()
        .filter(|term| available.contains(*term))
        .count();
    Decimal::from(matched as u64) / Decimal::from(required.len() as u64)
}

/// Two or more whitespace words stay those words. One word, or none, becomes
/// overlapping character pairs so text without spaces, including CJK, still matches.
fn lexical_terms(value: &str) -> HashSet<String> {
    let words = whitespace_words(value);
    if words.len() > 1 {
        return words.into_iter().collect();
    }
    character_bigrams(value)
}

fn whitespace_words(value: &str) -> Vec<String> {
    value
        .split_whitespace()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn character_bigrams(value: &str) -> HashSet<String> {
    let chars: Vec<char> = value.chars().filter(|ch| !ch.is_whitespace()).collect();
    chars
        .windows(2)
        .map(|window| window.iter().collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_replay_uses_exact_versions_and_never_current_pointers() {
        let source = include_str!("mod.rs");
        let replay = source
            .split_once("async fn retrieve_v2(")
            .unwrap()
            .1
            .split_once("async fn validate_supported_policy_v2(")
            .unwrap()
            .0;
        assert!(!replay.contains("current_version_id"));
        assert!(!replay.contains("pv.status='active'"));
        assert!(replay.contains("pv.id=ANY($2::uuid[])"));
        assert!(source.contains("retrieve_frozen_evidence_v3"));
        assert!(source.contains("KnowledgeRetrievalError::DigestMismatch"));
    }

    #[test]
    fn contract_dispatch_accepts_only_v1_lexical_retrieval() {
        assert_eq!(
            dispatch_contract(KNOWLEDGE_EVIDENCE_CONTRACT_V1).unwrap(),
            RetrievalContract::LexicalV1
        );

        let v2_error = dispatch_contract(KNOWLEDGE_EVIDENCE_CONTRACT_V2).unwrap_err();
        assert!(matches!(
            &v2_error,
            KnowledgeRetrievalError::InvalidRequest(_)
        ));
        assert!(
            v2_error
                .to_string()
                .contains("not available until the v2 implementation")
        );

        let unknown_error = dispatch_contract("knowledge-evidence-v99").unwrap_err();
        assert!(matches!(
            &unknown_error,
            KnowledgeRetrievalError::InvalidRequest(_)
        ));
        assert!(
            unknown_error
                .to_string()
                .contains("unsupported knowledge evidence contract: knowledge-evidence-v99")
        );
    }

    #[test]
    fn chinese_lexical_score_is_nonzero_without_whitespace() {
        assert!(lexical_score("支持国密算法", "设备完整支持国密算法套件") > Decimal::ZERO);
    }

    fn candidate(
        product: u128,
        version: u128,
        document: u128,
        chunk_id: u128,
        content: &str,
    ) -> ExactCandidateV2 {
        ExactCandidateV2 {
            document_id: Uuid::from_u128(document),
            source_chunk_id: Uuid::from_u128(chunk_id),
            product_id: Uuid::from_u128(product),
            product_version_id: Uuid::from_u128(version),
            frozen_document_display_name: format!("{document}.txt"),
            chunk_utf8: content.into(),
            source_type: KnowledgeSourceTypeV2::Text,
        }
    }

    fn exact_policy(
        max_hits: u32,
        max_chunk_bytes: u32,
        max_total_bytes: u64,
    ) -> RetrievalPolicyIdentityV1 {
        RetrievalPolicyIdentityV1 {
            contract_version: KNOWLEDGE_EVIDENCE_CONTRACT_V2.into(),
            policy_sha256: "a".repeat(64),
            max_hits,
            max_chunk_bytes,
            max_total_bytes,
        }
    }

    #[test]
    fn exact_normalization_matches_verifier_for_chinese_whitespace_and_case() {
        assert_eq!(normalize_exact_v2(" 支\t持\n国 密 "), "支持国密");
        assert_eq!(normalize_exact_v2(" A中\u{2003}Bc "), "a中bc");
        assert!(normalize_exact_v2("设备支持 国密算法").contains(&normalize_exact_v2("支 持国密")));
    }

    #[test]
    fn exact_selection_is_deterministic_for_sizes_ties_and_dense_final_sequence() {
        let input = vec![
            candidate(1, 10, 30, 300, "aa"),
            candidate(1, 10, 20, 201, "aa"),
            candidate(1, 10, 20, 200, "aa"),
            candidate(2, 20, 40, 400, "z"),
        ];
        let first = select_exact_prefix_v2(input.clone(), &exact_policy(4, 10, 100)).unwrap();
        let second =
            select_exact_prefix_v2(input.into_iter().rev().collect(), &exact_policy(4, 10, 100))
                .unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first
                .hits
                .iter()
                .map(|hit| hit.source_chunk_id)
                .collect::<Vec<_>>(),
            vec![
                Uuid::from_u128(200),
                Uuid::from_u128(400),
                Uuid::from_u128(201),
                Uuid::from_u128(300)
            ]
        );
        assert_eq!(
            first
                .hits
                .iter()
                .enumerate()
                .map(|(index, _)| index + 1)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn exact_selection_v_greater_than_k_preserves_fair_prefix_and_metrics() {
        let selection = select_exact_prefix_v2(
            vec![
                candidate(3, 30, 30, 300, "x"),
                candidate(1, 10, 12, 102, "xx"),
                candidate(1, 10, 11, 101, "x"),
                candidate(2, 20, 20, 200, "x"),
            ],
            &exact_policy(2, 10, 100),
        )
        .unwrap();
        assert_eq!(selection.exact_versions_truncated, 1);
        assert_eq!(selection.exact_hits_truncated, 2);
        assert_eq!(
            selection
                .hits
                .iter()
                .map(|hit| hit.product_version_id)
                .collect::<Vec<_>>(),
            vec![Uuid::from_u128(10), Uuid::from_u128(20)]
        );
    }

    #[test]
    fn exact_selection_b_skips_count_byte_and_oversized_candidates() {
        let candidates = vec![
            candidate(1, 10, 10, 100, "x"),
            candidate(1, 10, 10, 101, "yy"),
            candidate(1, 10, 10, 102, "zzz"),
            candidate(1, 10, 10, 103, "oversized"),
        ];
        let byte_limited =
            select_exact_prefix_v2(candidates.clone(), &exact_policy(4, 3, 3)).unwrap();
        assert_eq!(byte_limited.hits.len(), 2);
        assert_eq!(byte_limited.exact_hits_truncated, 2);
        let count_limited = select_exact_prefix_v2(candidates, &exact_policy(2, 20, 100)).unwrap();
        assert_eq!(count_limited.hits.len(), 2);
        assert_eq!(count_limited.exact_hits_truncated, 2);
    }

    #[test]
    fn exact_selection_fails_closed_for_primary_chunk_or_total_bytes() {
        let oversized = select_exact_prefix_v2(
            vec![candidate(1, 10, 10, 100, "large")],
            &exact_policy(1, 4, 100),
        );
        assert!(matches!(
            oversized,
            Err(KnowledgeRetrievalError::QuotaExceeded(_))
        ));

        let total = select_exact_prefix_v2(
            vec![
                candidate(1, 10, 10, 100, "aaa"),
                candidate(2, 20, 20, 200, "bbb"),
            ],
            &exact_policy(2, 10, 5),
        );
        assert!(matches!(
            total,
            Err(KnowledgeRetrievalError::QuotaExceeded(_))
        ));

        let empty = select_exact_prefix_v2(Vec::new(), &exact_policy(2, 10, 10)).unwrap();
        assert!(empty.hits.is_empty());
        assert_eq!(empty.exact_versions_truncated, 0);
        assert_eq!(empty.exact_hits_truncated, 0);
    }

    fn reranked_candidate(
        id: u128,
        content: &str,
        rank: u32,
    ) -> rerank_v2::RerankedSemanticCandidateV2 {
        rerank_v2::RerankedSemanticCandidateV2 {
            candidate: semantic_v2::SemanticCandidateV2 {
                document_id: Uuid::from_u128(id + 100),
                source_chunk_id: Uuid::from_u128(id),
                product_id: Uuid::from_u128(id + 200),
                product_version_id: Uuid::from_u128(id + 300),
                frozen_document_display_name: "manual.pdf".into(),
                chunk_utf8: content.into(),
                chunk_sha256: hex::encode(Sha256::digest(content.as_bytes())),
                chunk_byte_length: content.len() as u64,
                source_type: KnowledgeSourceTypeV2::Text,
                vector_rank: Some(rank),
                keyword_rank: None,
                exact_rrf_score: semantic_v2::ExactRationalV2 {
                    numerator: 1,
                    denominator: u128::from(rank + 60),
                },
                pre_rerank_rrf_rank: rank,
            },
            score_millionths: 500_000,
        }
    }

    #[test]
    fn semantic_tail_skips_and_counts_count_chunk_and_total_quota_excess() {
        let mut hits = Vec::new();
        let chunk_policy = exact_policy(3, 3, 100);
        let truncated = append_semantic_tail_v2(
            &mut hits,
            vec![
                reranked_candidate(1, "wide", 1),
                reranked_candidate(2, "ok", 2),
            ],
            "product_line",
            &chunk_policy,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(truncated, 1);

        let mut hits = Vec::new();
        let total_policy = exact_policy(3, 10, 3);
        let truncated = append_semantic_tail_v2(
            &mut hits,
            vec![
                reranked_candidate(3, "aa", 1),
                reranked_candidate(4, "bb", 2),
            ],
            "product_line",
            &total_policy,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(truncated, 1);

        let mut hits = Vec::new();
        let count_policy = exact_policy(1, 10, 100);
        let truncated = append_semantic_tail_v2(
            &mut hits,
            vec![reranked_candidate(5, "a", 1), reranked_candidate(6, "b", 2)],
            "product_line",
            &count_policy,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(truncated, 1);
    }

    #[test]
    fn utf8_snapshot_validator_rejects_non_boundary_offsets() {
        let chunk = "中A";
        let hit = KnowledgeEvidenceHitV1 {
            schema_version: 1,
            document_id: Uuid::new_v4(),
            source_chunk_id: Uuid::new_v4(),
            product_id: Uuid::new_v4(),
            product_version_id: Uuid::new_v4(),
            workspace_kind: "product_line".into(),
            frozen_document_display_name: "手册.pdf".into(),
            chunk_utf8: chunk.into(),
            chunk_sha256: hex::encode(Sha256::digest(chunk.as_bytes())),
            chunk_byte_length: chunk.len() as u64,
            quote_start_offset: 1,
            quote_end_offset: chunk.len() as u64,
            offset_unit: UTF8_BYTE_OFFSET_UNIT.into(),
            retrieval_rank: 1,
            retrieval_raw_score: "1.000000".into(),
            retrieval_contract_version: KNOWLEDGE_EVIDENCE_CONTRACT_V1.into(),
        };
        let policy = RetrievalPolicyIdentityV1 {
            contract_version: KNOWLEDGE_EVIDENCE_CONTRACT_V1.into(),
            policy_sha256: "0".repeat(64),
            max_hits: 1,
            max_chunk_bytes: 1024,
            max_total_bytes: 1024,
        };
        let batch = KnowledgeEvidenceBatchV1 {
            schema_version: KNOWLEDGE_EVIDENCE_SCHEMA_V1,
            eligible_versions: vec![EligibleEvidenceVersionV1 {
                product_id: hit.product_id,
                product_version_id: hit.product_version_id,
                workspace_kind: "product_line".into(),
                frozen_display_name: hit.product_version_id.to_string(),
            }],
            hits: vec![hit],
        };
        assert!(validate_evidence_batch("product_line", &batch, &policy).is_err());
    }
}
