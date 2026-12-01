"""Verify that the deployed wheel contains the tender runtime entry points."""
import sys
from zipfile import ZipFile

required = {
    "docreader/integrations/tender_bridge/rpc.py",
    "docreader/integrations/tender_bridge/commands.py",
    "docreader/jobs/authoring.py",
    "docreader/service_health.py",
    "docreader/tender/authoring/pipeline.py",
    "docreader/tender/authoring/export.py",
    "docreader/tender/directory/compiler.py",
    "docreader/tender/directory/contracts.py",
    "docreader/tender/directory/layout.py",
    "docreader/tender/directory/source_binding.py",
    "docreader/tender/directory/sources.py",
}

if len(sys.argv) != 2:
    raise SystemExit("expected exactly one DocReader wheel")
with ZipFile(sys.argv[1]) as archive:
    missing = sorted(required.difference(archive.namelist()))
if missing:
    raise SystemExit("missing DocReader runtime modules: " + ", ".join(missing))
