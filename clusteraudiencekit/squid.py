"""Deprecated alias for :mod:`clusteraudiencekit.squid_crm`.

The module is named after the Squid-CRM repository. This alias keeps existing
``import clusteraudiencekit.squid`` code working and will be removed in a
future release.
"""
import warnings

from clusteraudiencekit.squid_crm import *

warnings.warn(
    "clusteraudiencekit.squid is deprecated; import clusteraudiencekit.squid_crm instead",
    DeprecationWarning,
    stacklevel=2,
)
