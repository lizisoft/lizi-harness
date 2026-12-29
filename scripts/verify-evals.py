"""Run Lizi Harness 3.0 paired evaluations from a checkout, including with Python isolated mode."""
from pathlib import Path
import runpy

runpy.run_path(str(Path(__file__).resolve().parents[1] / "evals" / "run.py"), run_name="__main__")
