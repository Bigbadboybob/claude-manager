"""C3 API/PG acceptance and OFF parity; messaging has replicated Rust tests."""
from __future__ import annotations

import os
import unittest
from pathlib import Path
from unittest import mock

from dispatch import member_continuity


class Schema(unittest.TestCase):
    def test_default_is_off_and_schema_has_no_data_updates(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertFalse(member_continuity.enabled())
        text = (Path(__file__).parents[2] / 'sql/052_member_continuity.sql').read_text()
        self.assertNotRegex(text, r'\bUPDATE\s+\w+\s+SET')
        self.assertNotIn('CREATE TRIGGER', text)

    def test_continuity_switch_is_independent_of_consumer_inheritance(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'on'}, clear=True):
            self.assertFalse(member_continuity.enabled())
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'on'}, clear=True):
            self.assertTrue(member_continuity.enabled())
