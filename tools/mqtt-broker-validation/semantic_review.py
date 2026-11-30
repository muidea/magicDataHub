#!/usr/bin/env python3
"""Verify digest-bound independent semantic review of all 63 MQTT oracle & upstream audit items."""
import hashlib
import sys

from common import InputError, ROOT, read_json
from oracle_sufficiency import load_ledger
from schema_check import check
from upstream_audit import load_assessment

CONTROLLED_FILES = (
    'oracle-sufficiency.json',
    'normative-map.json',
    'upstream-audit.json',
    'catalog.json',
    'upstream.lock.json',
    'adapters.py',
)


def current_digests(root=ROOT):
    return {
        name: hashlib.sha256((root / name).read_bytes()).hexdigest()
        for name in CONTROLLED_FILES
    }


def validate_review(value, ledger=None, assessment=None, root=ROOT):
    check('semantic-review', value)
    if value['review_scope'] != 'selected-scope-targeted-evidence-only':
        raise InputError('invalid review_scope')
    if value['full_conformance_claim'] != 'Partial':
        raise InputError('selected-scope semantic review cannot claim full conformance')
    if value['independent_approvals'] < 1:
        raise InputError('independent_approvals must be at least 1')

    expected_digests = current_digests(root=root)
    for name, expected in expected_digests.items():
        if value['bound_digests'].get(name) != expected:
            raise InputError(f'stale or mismatched bound digest for {name}')

    if ledger is None:
        ledger = load_ledger(root / 'oracle-sufficiency.json')
    if assessment is None:
        assessment = load_assessment(root / 'upstream-audit.json')

    def check_set(reviews, expected_keys, key_fn, label):
        seen = set()
        for item in reviews:
            key = key_fn(item)
            if key in seen or key not in expected_keys:
                raise InputError(f'invalid or duplicate {label} review key: {key}')
            seen.add(key)
        if seen != expected_keys:
            raise InputError(f'{label} reviews must match exact controlled set')

    check_set(
        value['selected_id_reviews'],
        {e['id'] for e in ledger['selected_id_oracles']},
        lambda r: r['id'],
        'selected_id',
    )
    check_set(
        value['compound_atom_reviews'],
        {(e['parent_id'], e['key']) for e in ledger['compound_atom_oracles']},
        lambda r: (r['parent_id'], r['key']),
        'compound_atom',
    )
    check_set(
        value['mixed_qos_reviews'],
        {e['id'] for e in ledger['mixed_qos_draft_oracles']},
        lambda r: r['id'],
        'mixed_qos',
    )
    check_set(
        value['internal_obligation_reviews'],
        {e['id'] for e in ledger['internal_obligation_oracles']},
        lambda r: r['id'],
        'internal_obligation',
    )
    check_set(
        value['upstream_asset_reviews'],
        {a['id'] for p in assessment['projects'] for a in p['assets']},
        lambda r: r['id'],
        'upstream_asset',
    )
    return value


def load_semantic_review(path=ROOT / 'semantic-review.json'):
    return validate_review(read_json(path))


def main():
    try:
        review = load_semantic_review()
        all_rows = (
            review['selected_id_reviews']
            + review['compound_atom_reviews']
            + review['mixed_qos_reviews']
            + review['internal_obligation_reviews']
            + review['upstream_asset_reviews']
        )
        approved = sum(1 for r in all_rows if r['verdict'] == 'approved_targeted_scope')
        follow_up = sum(1 for r in all_rows if r['verdict'] == 'needs_follow_up')
        print(
            f"Semantic review valid: {len(all_rows)}/63 items reviewed "
            f"(approved_targeted_scope={approved}, needs_follow_up={follow_up}); "
            f"reviewer={review['reviewer_id']}; approvals={review['independent_approvals']}; "
            f"full_conformance_claim={review['full_conformance_claim']}."
        )
        return 0
    except (InputError, OSError, ValueError) as error:
        print('semantic-review rejected: ' + str(error), file=sys.stderr)
        return 2


if __name__ == '__main__':
    raise SystemExit(main())
