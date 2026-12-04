"""The two dependency lists of this module must name the same packages.

`stt/requirements.txt` is what a clone installs; the `[project] dependencies` in
`pyproject.toml` are what pip resolves for the distribution. Names and specifiers are
compared, not the comments, which carry each pin's reason.

`worker-proto` is only in the manifest: from a clone it is `worker_core/python` on
`PYTHONPATH`, not a package on an index.

Run: python -m pytest stt/python/test_packaging.py -q
"""

import tomllib
from pathlib import Path

MODULE = Path(__file__).resolve().parents[1]      # stt/
PYPROJECT = MODULE / "python" / "pyproject.toml"
REQUIREMENTS = MODULE / "requirements.txt"

# In the manifest and not in the requirements file (the module docstring says why).
# Anything else on one side only fails the test.
PATH_ROOTS = {"worker-proto"}


def _requirements():
    lines = REQUIREMENTS.read_text(encoding="utf-8").splitlines()
    return {
        line.strip()
        for line in lines
        if line.strip() and not line.lstrip().startswith("#")
    }


def _declared():
    manifest = tomllib.loads(PYPROJECT.read_text(encoding="utf-8"))
    return set(manifest["project"]["dependencies"])


def test_the_manifest_and_the_requirements_file_install_the_same_things():
    declared = {d for d in _declared() if _name(d) not in PATH_ROOTS}
    required = _requirements()
    assert declared == required, (
        "stt/requirements.txt and stt/python/pyproject.toml disagree:\n"
        f"  only in the manifest    : {sorted(declared - required)}\n"
        f"  only in the requirements: {sorted(required - declared)}"
    )


def test_the_manifest_names_the_protocol_it_layers_on():
    # This package depends on the protocol module and the protocol module on nothing, so
    # a worker never installs a domain package to get its protocol.
    assert any(_name(d) == "worker-proto" for d in _declared())


def _name(requirement):
    """The distribution name out of a requirement string — enough for the pins here."""
    for sep in ("==", ">=", "<=", "~=", ">", "<", "["):
        if sep in requirement:
            return requirement.split(sep, 1)[0].strip()
    return requirement.strip()
