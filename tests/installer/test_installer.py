#!/usr/bin/env python3
"""Host JVM regression test. Optionally set TEST_APK to include a local APK."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SOURCE = HERE.parents[1] / "crates/egui-android/java/com/github/egui_mobile/ApkInstaller.java"


class InstallerTest(unittest.TestCase):
    def test_streaming_and_failure_cleanup(self):
        with tempfile.TemporaryDirectory(prefix="egui-installer-") as tmp:
            subprocess.run(
                ["javac", "-proc:none", "-d", tmp, SOURCE, *HERE.glob("*.java")],
                check=True,
                timeout=60,
            )
            cmd = ["java", "-ea", "-Xmx32m", "-cp", tmp, "com.github.egui_mobile.InstallerTest", tmp]
            if apk := os.getenv("TEST_APK"):
                cmd.append(apk)
            subprocess.run(cmd, check=True, timeout=120)


if __name__ == "__main__":
    unittest.main()
