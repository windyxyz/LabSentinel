"""Export the checked-in white-coat confirmation graph from local Ultralytics assets."""

import argparse
import contextlib
import importlib.util
import shutil
import sys
import tempfile
from pathlib import Path


def _maybe_slim(onnx_path: Path) -> None:
    """LS-012：可选调用 onnxslim 精简计算图，缺包时友好提示不中断导出。"""
    if importlib.util.find_spec("onnxslim") is None:
        print(f"[warn] 未安装 onnxslim，已跳过精简（安装：{sys.executable} -m pip install onnxslim）")
        return
    import onnx
    import onnxslim

    slimmed = onnxslim.slim(str(onnx_path))
    onnx.checker.check_model(slimmed)
    onnx.save(slimmed, str(onnx_path))
    print(f"[slim] onnxslim 精简完成: {onnx_path.name}（{onnx_path.stat().st_size / 1e6:.2f} MB）")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkpoint", type=Path, help="Local yoloe-26n-seg.pt")
    parser.add_argument("text_encoder", type=Path, help="Local mobileclip2_b.ts")
    parser.add_argument("output", type=Path, help="Output ONNX file")
    parser.add_argument("--slim", action="store_true",
                        help="Export new candidates with onnxslim graph simplification (off by default to preserve locked hash)")
    args = parser.parse_args()
    checkpoint = args.checkpoint.resolve(strict=True)
    encoder = args.text_encoder.resolve(strict=True)
    output = args.output.resolve()
    if output.exists():
        parser.error("output already exists")

    from ultralytics import YOLOE

    prompts = ["white lab coat", "white sweater", "casual jacket", "surgical face mask"]
    with tempfile.TemporaryDirectory(prefix="ls-coat-export-") as work, contextlib.chdir(work):
        shutil.copyfile(checkpoint, "yoloe-26n-seg.pt")
        shutil.copyfile(encoder, "mobileclip2_b.ts")
        source = YOLOE("yoloe-26n-seg.pt")
        detector = YOLOE("yoloe-26n.yaml").load("yoloe-26n-seg.pt")
        detector.set_classes(prompts, source.get_text_pe(prompts))
        exported = detector.export(format="onnx", imgsz=640, batch=1, dynamic=False,
                                   opset=17, simplify=False, nms=False, device="cpu")
        if args.slim:
            _maybe_slim(Path(exported))
        shutil.copyfile(exported, output)


if __name__ == "__main__":
    main()
