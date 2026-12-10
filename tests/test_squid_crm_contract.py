"""Tests for the pure-data Squid-CRM custom-object contract."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = ROOT / "clusteraudiencekit" / "squid_crm.py"
spec = importlib.util.spec_from_file_location("cak_squid_contract", MODULE_PATH)
squid_crm = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(squid_crm)


def test_ids_are_stable_and_distinct():
    one = squid_crm.segment_id("Champions", "rfm", "def-1")
    two = squid_crm.segment_id("Champions", "rfm", "def-1")
    other = squid_crm.segment_id("Champions", "cluster", "def-1")
    assert one == two
    assert one.startswith("cak_seg_")
    assert len(one) == len("cak_seg_") + 24
    assert other != one
    membership = squid_crm.membership_id(one, "customer-7")
    assert membership == squid_crm.membership_id(one, "customer-7")
    assert membership.startswith("cak_mem_")


def test_segment_and_membership_records_are_pii_free():
    segment = squid_crm.segment_record(
        name="Champions",
        segment_type="rfm",
        member_count=42,
        generated_at="2026-10-23T00:00:00Z",
        definition_hash="def-1",
    )
    assert segment["source"] == "clusteraudiencekit"
    assert segment["schemaVersion"] == "1"
    assert segment["memberCount"] == 42
    assert "email" not in segment

    membership = squid_crm.membership_record(
        segment=segment["segmentId"],
        customer_id="customer-7",
        assigned_at="2026-10-23T00:00:00Z",
        score=0.91,
        rfm_segment="Champions",
    )
    assert membership["segmentId"] == segment["segmentId"]
    assert membership["score"] == 0.91
    assert "email" not in membership


def test_email_like_customer_id_is_rejected():
    segment = squid_crm.segment_id("Champions", "rfm")
    try:
        squid_crm.membership_record(segment=segment, customer_id="a@b.c")
    except ValueError as error:
        assert "opaque" in str(error)
    else:
        raise AssertionError("email-like customer id must be rejected")


def test_manifest_defines_both_custom_objects():
    manifest = squid_crm.manifest()
    names = {obj["namePlural"] for obj in manifest["objects"]}
    assert names == {"audienceSegments", "audienceSegmentMemberships"}
    assert manifest["objects"][0]["unique_fields"] == ["segmentId"]
    assert manifest["objects"][1]["unique_fields"] == ["membershipId"]


def test_write_plan_batches_and_is_deterministic():
    segments = [
        squid_crm.segment_record(
            name=f"Segment {i}",
            segment_type="cluster",
            member_count=i,
            generated_at="2026-10-23T00:00:00Z",
            use="activation",
            purpose="advertising",
        )
        for i in range(3)
    ]
    memberships = [
        squid_crm.membership_record(
            segment=segments[0]["segmentId"],
            customer_id=f"customer-{i}",
            assigned_at="2026-10-23T00:00:00Z",
        )
        for i in range(3)
    ]
    plan_a = squid_crm.write_plan(segments, memberships, batch_size=2)
    plan_b = squid_crm.write_plan(segments, memberships, batch_size=2)
    assert plan_a["idempotency"]["value"] == plan_b["idempotency"]["value"]
    assert plan_a["idempotency"]["header"] == "Idempotency-Key"
    objects = [op["object"] for op in plan_a["operations"]]
    assert objects.count("audienceSegments") == 2
    assert objects.count("audienceSegmentMemberships") == 2
    assert plan_a["operations"][0]["lookup"]["query"].startswith("filter=segmentId")


def test_schema_files_parse_and_require_stable_ids():
    for name, required in (
        ("segment.schema.json", "segmentId"),
        ("segment-membership.schema.json", "membershipId"),
    ):
        schema = json.loads((ROOT / "schemas" / "squid-crm" / "v1" / name).read_text())
        assert required in schema["required"]
        assert schema["additionalProperties"] is False


def test_segments_are_analytical_by_default_and_memberships_stay_in():
    segment = squid_crm.segment_record(name="Champions", segment_type="rfm", member_count=1)
    assert segment["segmentUse"] == "analytical"
    assert "activationPurpose" not in segment
    member = squid_crm.membership_record(segment=segment["segmentId"], customer_id="c1")
    assert squid_crm.write_plan([segment], [])["operations"][0]["object"] == "audienceSegments"
    try:
        squid_crm.write_plan([segment], [member])
    except ValueError as error:
        assert "analytical" in str(error)
    else:
        raise AssertionError("analytical memberships must not be written out")


def test_activation_segments_need_a_consent_purpose():
    for kwargs in ({"use": "activation"}, {"use": "activation", "purpose": "analytics"}, {"purpose": "advertising"}):
        try:
            squid_crm.segment_record(name="X", segment_type="rfm", member_count=0, **kwargs)
        except ValueError:
            continue
        raise AssertionError(f"accepted {kwargs}")


def _record(subject, advertising="granted", status="active", revision=1):
    rec = {
        "schema": "consent.v1",
        "consent_id": f"c-{subject}",
        "subject_id": subject,
        "source": "cmp",
        "policy_version": "2026.1",
        "consent_revision": revision,
        "status": status,
        "purposes": {"advertising": advertising},
        "vendors": {"meta": "granted"},
        "collected_at": "2026-01-01T00:00:00Z",
        "effective_at": "2026-01-01T00:00:00Z",
    }
    if status == "withdrawn":
        rec["withdrawn_at"] = "2026-02-01T00:00:00Z"
    return rec


def test_consented_members_filters_with_pyconsent():
    import pytest

    pytest.importorskip("pyconsent")
    records = {
        "c1": _record("c1"),
        "c2": _record("c2", advertising="denied"),
        "c3": _record("c3", status="withdrawn", revision=2),
    }
    result = squid_crm.consented_members(["c1", "c2", "c3", "c4"], records, "advertising", vendor="meta")
    assert result["kept"] == ["c1"]
    assert sum(result["suppressed"].values()) == 3
    assert any(k.startswith("consent:UNKNOWN") for k in result["suppressed"])
    # The vendor is checked too.
    records["c1"]["vendors"] = {"meta": "denied"}
    assert squid_crm.consented_members(["c1"], records, "advertising", vendor="meta")["kept"] == []
    assert squid_crm.consented_members(["c1"], records, "advertising")["kept"] == ["c1"]


def test_consented_members_drops_restricted_customers(tmp_path, monkeypatch):
    import pytest

    pytest.importorskip("pyconsent")
    pydsr = pytest.importorskip("pydsr", minversion="0.3.0")
    key = "0123456789abcdef-test-key"
    monkeypatch.setenv("PYDSR_ERASURE_KEY", key)
    db = tmp_path / "erasure.db"
    reg = pydsr.ErasureRegistry(str(db), key=key)
    reg.restrict({"subject_id": "c2"}, "dsr_1", ["all"])
    reg.restrict({"subject_id": "c3"}, "dsr_2", ["direct_marketing"])
    reg.restrict({"subject_id": "c4"}, "dsr_3", ["analytics"])  # not this use
    records = {c: _record(c) for c in ("c1", "c2", "c3", "c4")}
    result = squid_crm.consented_members(["c1", "c2", "c3", "c4"], records, "advertising", restrictions=db)
    assert result["kept"] == ["c1", "c4"]
    assert result["suppressed"] == {"restriction:direct_marketing": 2}


def test_segment_schema_declares_use():
    schema = json.loads((ROOT / "schemas" / "squid-crm" / "v1" / "segment.schema.json").read_text())
    assert "segmentUse" in schema["required"]
    assert schema["properties"]["segmentUse"]["enum"] == ["analytical", "activation"]
