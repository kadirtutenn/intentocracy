"""Test that all decision traffic goes through DecisionPlane admission."""
import ast
from pathlib import Path


def find_direct_decide_calls():
    """Scan src/ for direct .decide() or .consult() calls outside plane/ollaya modules.
    Returns list of (file, line, caller, code_context) tuples."""
    violations = []
    src_dir = Path(__file__).parent.parent / "src"

    for py_file in src_dir.rglob("*.py"):
        # Skip plane.py and ollaya.py (they are allowed to call OllayaClient)
        if py_file.name in ("plane.py", "ollaya.py"):
            continue

        try:
            with open(py_file) as f:
                source_lines = f.readlines()
                tree = ast.parse("".join(source_lines), filename=str(py_file))
        except SyntaxError:
            continue

        for node in ast.walk(tree):
            # Look for method calls: obj.decide(...) or obj.consult(...)
            if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
                attr_name = node.func.attr
                # Detect decide() or consult() calls
                if attr_name in ("decide", "consult"):
                    # Check if called on a simple name (not a module call)
                    if isinstance(node.func.value, ast.Name):
                        obj_name = node.func.value.id
                        # Flag potentially direct OllayaClient calls
                        # These should go through DecisionPlane.ask() instead
                        if obj_name in ("ollaya", "client"):
                            line_no = node.lineno
                            # Get source line for context
                            code_line = source_lines[line_no - 1].strip() if line_no <= len(source_lines) else ""
                            violations.append((
                                py_file.relative_to(src_dir),
                                line_no,
                                f"{obj_name}.{attr_name}()",
                                code_line
                            ))

    return violations


def test_no_direct_decide_outside_plane():
    """Fail if any direct .decide() or .consult() calls are found outside plane/ollaya.

    All Ollaya traffic must route through DecisionPlane.ask() to respect admission control,
    priority queuing, backpressure limits, and cache coherency.
    """
    violations = find_direct_decide_calls()

    if violations:
        msg = "Found direct OllayaClient method calls that bypass DecisionPlane admission:\n\n"
        for file, line, caller, code_line in violations:
            msg += f"  {file}:{line}: {caller}\n"
            if code_line:
                msg += f"    Code: {code_line}\n"
        msg += "\nAll Ollaya traffic must route through DecisionPlane.ask() (for cached decisions)\n"
        msg += "or plane.consult() (for legacy contracts).\n"
        msg += "This ensures admission control, priority handling, and bounded concurrency."
        raise AssertionError(msg)
