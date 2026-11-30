import copy
import unittest

from common import InputError
from oracle_sufficiency import load_ledger
from semantic_review import current_digests, load_semantic_review, validate_review
from upstream_audit import load_assessment


class SemanticReviewTests(unittest.TestCase):
    def setUp(self):
        self.ledger = load_ledger()
        self.assessment = load_assessment()
        self.review = load_semantic_review()

    def test_current_semantic_review_covers_all_63_items_and_binds_digests(self):
        self.assertEqual(self.review['independent_approvals'], 1)
        self.assertEqual(self.review['full_conformance_claim'], 'Partial')
        self.assertEqual(self.review['review_scope'], 'selected-scope-targeted-evidence-only')
        self.assertEqual(self.review['bound_digests'], current_digests())
        total = (
            len(self.review['selected_id_reviews'])
            + len(self.review['compound_atom_reviews'])
            + len(self.review['mixed_qos_reviews'])
            + len(self.review['internal_obligation_reviews'])
            + len(self.review['upstream_asset_reviews'])
        )
        self.assertEqual(total, 63)

    def test_stale_digest_or_self_contradiction_rejected(self):
        bad_digest = copy.deepcopy(self.review)
        bad_digest['bound_digests']['oracle-sufficiency.json'] = '0' * 64
        with self.assertRaises(InputError):
            validate_review(bad_digest, ledger=self.ledger, assessment=self.assessment)

        bad_adapters = copy.deepcopy(self.review)
        bad_adapters['bound_digests']['adapters.py'] = 'f' * 64
        with self.assertRaises(InputError):
            validate_review(bad_adapters, ledger=self.ledger, assessment=self.assessment)

    def test_full_conformance_upgrade_or_zero_approvals_rejected(self):
        for patch in (
            {'full_conformance_claim': 'CONFORMANT'},
            {'independent_approvals': 0},
            {'review_scope': 'full-mqtt311-conformance'},
        ):
            broken = copy.deepcopy(self.review)
            broken.update(patch)
            with self.assertRaises(InputError):
                validate_review(broken, ledger=self.ledger, assessment=self.assessment)

    def test_missing_or_empty_item_review_rejected(self):
        for section in (
            'selected_id_reviews',
            'compound_atom_reviews',
            'mixed_qos_reviews',
            'internal_obligation_reviews',
            'upstream_asset_reviews',
        ):
            broken = copy.deepcopy(self.review)
            broken[section].pop()
            with self.assertRaises(InputError):
                validate_review(broken, ledger=self.ledger, assessment=self.assessment)

        empty_rationale = copy.deepcopy(self.review)
        empty_rationale['selected_id_reviews'][0]['semantic_rationale'] = ''
        with self.assertRaises(InputError):
            validate_review(empty_rationale, ledger=self.ledger, assessment=self.assessment)

        empty_gaps = copy.deepcopy(self.review)
        empty_gaps['upstream_asset_reviews'][0]['remaining_gaps'] = []
        with self.assertRaises(InputError):
            validate_review(empty_gaps, ledger=self.ledger, assessment=self.assessment)


if __name__ == '__main__':
    unittest.main()
