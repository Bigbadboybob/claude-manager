"""S6 C3 member messaging and explicit handover, independently disabled.

The API owns route revisions. Daemons publish its complete projection through
the messaging coordinator; participant-authored names cannot change a route.
Handover decisions record responsibility separately from immutable attribution.
"""
from __future__ import annotations

import os


def enabled() -> bool:
    return os.environ.get('CM_MEMBER_CONTINUITY', 'off').strip().lower() == 'on'
