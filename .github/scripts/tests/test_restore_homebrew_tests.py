import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).parents[1] / "restore_homebrew_tests.py"


def load_helper():
    if not SCRIPT.exists():
        raise AssertionError(f"helper script is missing: {SCRIPT}")
    spec = importlib.util.spec_from_file_location("restore_homebrew_tests", SCRIPT)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


class RestoreHomebrewTestsTest(unittest.TestCase):
    def test_inserts_source_test_before_formula_end(self):
        source_text = '''class GgStack < Formula
  desc "CLI binary"

  test do
    assert_match version.to_s, shell_output("#{bin}/gg --version")
  end
end
'''
        generated_text = '''class GgStack < Formula
  desc "Generated CLI binary"

  def install
    bin.install "gg"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(source_text, encoding="utf-8")
            target.write_text(generated_text, encoding="utf-8")

            load_helper().restore_pairs([(source, target)])

            result = target.read_text(encoding="utf-8")

        self.assertIn(
            '''  test do
    assert_match version.to_s, shell_output("#{bin}/gg --version")
  end
''',
            result,
        )
        self.assertEqual(result.count("  test do\n"), 1)
        self.assertTrue(result.endswith("  end\nend\n"))

    def test_replaces_generated_test_instead_of_duplicating_it(self):
        source_text = '''class GgStack < Formula
  test do
    assert_match version.to_s, shell_output("#{bin}/gg --version")
  end
end
'''
        generated_text = '''class GgStack < Formula
  def install
    bin.install "gg"
  end

  test do
    system "false"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(source_text, encoding="utf-8")
            target.write_text(generated_text, encoding="utf-8")

            load_helper().restore_pairs([(source, target)])

            result = target.read_text(encoding="utf-8")

        self.assertNotIn('system "false"', result)
        self.assertIn('shell_output("#{bin}/gg --version")', result)
        self.assertEqual(result.count("  test do\n"), 1)

    def test_preserves_mcp_heredoc_and_nested_request_content_exactly(self):
        test_block = '''  test do
    request = <<~JSON
      {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"homebrew-test","version":"1.0"}}}
    JSON
    output = pipe_output(bin/"gg-mcp", request, 0)
    assert_match '\"id\":1', output
    assert_match '\"capabilities\":{\"tools\":{}}', output
  end
'''
        source_text = f'''class GgMcp < Formula
  desc "MCP server"

{test_block}end
'''
        generated_text = '''class GgMcp < Formula
  desc "Generated MCP server"

  def install
    bin.install "gg-mcp"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(source_text, encoding="utf-8")
            target.write_text(generated_text, encoding="utf-8")

            load_helper().restore_pairs([(source, target)])

            result = target.read_text(encoding="utf-8")

        self.assertIn(test_block, result)
        self.assertEqual(result.count(test_block), 1)

    def test_rejects_duplicate_source_test_blocks(self):
        source_text = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end

  test do
    system "gg", "help"
  end
end
'''
        generated_text = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(source_text, encoding="utf-8")
            target.write_text(generated_text, encoding="utf-8")
            helper = load_helper()

            with self.assertRaisesRegex(
                helper.FormulaError, "exactly one top-level test block"
            ):
                helper.restore_pairs([(source, target)])

            self.assertEqual(target.read_text(encoding="utf-8"), generated_text)

    def test_rejects_missing_source_test_block(self):
        formula = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(formula, encoding="utf-8")
            target.write_text(formula, encoding="utf-8")
            helper = load_helper()

            with self.assertRaisesRegex(
                helper.FormulaError, "exactly one top-level test block"
            ):
                helper.restore_pairs([(source, target)])

            self.assertEqual(target.read_text(encoding="utf-8"), formula)

    def test_rejects_malformed_generated_formula(self):
        source_text = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        malformed_text = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(source_text, encoding="utf-8")
            target.write_text(malformed_text, encoding="utf-8")
            helper = load_helper()

            with self.assertRaisesRegex(helper.FormulaError, "ambiguous class end"):
                helper.restore_pairs([(source, target)])

            self.assertEqual(target.read_text(encoding="utf-8"), malformed_text)

    def test_validation_failure_leaves_every_target_unchanged(self):
        maintained = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        generated = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''
        missing_test = '''class GgMcp < Formula
  def install
    bin.install "gg-mcp"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            valid_source = directory / "valid-saved.rb"
            valid_target = directory / "valid-generated.rb"
            invalid_source = directory / "invalid-saved.rb"
            invalid_target = directory / "invalid-generated.rb"
            valid_source.write_text(maintained, encoding="utf-8")
            valid_target.write_text(generated, encoding="utf-8")
            invalid_source.write_text(missing_test, encoding="utf-8")
            invalid_target.write_text(missing_test, encoding="utf-8")
            helper = load_helper()

            with self.assertRaises(helper.FormulaError):
                helper.restore_pairs(
                    [
                        (valid_source, valid_target),
                        (invalid_source, invalid_target),
                    ]
                )

            self.assertEqual(valid_target.read_text(encoding="utf-8"), generated)
            self.assertEqual(
                invalid_target.read_text(encoding="utf-8"), missing_test
            )

    def test_replaces_each_target_atomically(self):
        source_text = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        generated_text = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            target = directory / "generated.rb"
            source.write_text(source_text, encoding="utf-8")
            target.write_text(generated_text, encoding="utf-8")
            helper = load_helper()

            with mock.patch.object(
                helper.os, "replace", wraps=helper.os.replace
            ) as replace:
                helper.restore_pairs([(source, target)])

            replace.assert_called_once()
            self.assertEqual(replace.call_args.args[1], target)

    def test_rejects_duplicate_source_paths_before_any_writes(self):
        maintained = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        generated = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source = directory / "saved.rb"
            source_alias = directory / "saved-alias.rb"
            first_target = directory / "first-generated.rb"
            second_target = directory / "second-generated.rb"
            source.write_text(maintained, encoding="utf-8")
            source_alias.symlink_to(source)
            first_target.write_text(generated, encoding="utf-8")
            second_target.write_text(generated, encoding="utf-8")
            helper = load_helper()

            with self.assertRaisesRegex(helper.FormulaError, "duplicate source path"):
                helper.restore_pairs(
                    [
                        (source, first_target),
                        (source_alias, second_target),
                    ]
                )

            self.assertEqual(first_target.read_text(encoding="utf-8"), generated)
            self.assertEqual(second_target.read_text(encoding="utf-8"), generated)

    def test_rejects_duplicate_target_paths_before_any_writes(self):
        maintained = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        generated = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            first_source = directory / "first-saved.rb"
            second_source = directory / "second-saved.rb"
            target = directory / "generated.rb"
            target_alias = directory / "generated-alias.rb"
            first_source.write_text(maintained, encoding="utf-8")
            second_source.write_text(maintained, encoding="utf-8")
            target.write_text(generated, encoding="utf-8")
            target_alias.symlink_to(target)
            helper = load_helper()

            with self.assertRaisesRegex(helper.FormulaError, "duplicate target path"):
                helper.restore_pairs(
                    [
                        (first_source, target),
                        (second_source, target_alias),
                    ]
                )

            self.assertEqual(target.read_text(encoding="utf-8"), generated)
            self.assertTrue(target_alias.is_symlink())
            self.assertEqual(target_alias.read_text(encoding="utf-8"), generated)

    def test_rejects_formula_class_mismatch_before_any_writes(self):
        stack_maintained = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        stack_generated = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''
        mcp_generated = '''class GgMcp < Formula
  def install
    bin.install "gg-mcp"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            valid_source = directory / "valid-saved.rb"
            mismatch_source = directory / "mismatch-saved.rb"
            valid_target = directory / "valid-generated.rb"
            mismatch_target = directory / "mismatch-generated.rb"
            valid_source.write_text(stack_maintained, encoding="utf-8")
            mismatch_source.write_text(stack_maintained, encoding="utf-8")
            valid_target.write_text(stack_generated, encoding="utf-8")
            mismatch_target.write_text(mcp_generated, encoding="utf-8")
            helper = load_helper()

            with self.assertRaisesRegex(helper.FormulaError, "Formula class mismatch"):
                helper.restore_pairs(
                    [
                        (valid_source, valid_target),
                        (mismatch_source, mismatch_target),
                    ]
                )

            self.assertEqual(
                valid_target.read_text(encoding="utf-8"), stack_generated
            )
            self.assertEqual(
                mismatch_target.read_text(encoding="utf-8"), mcp_generated
            )

    def test_command_line_restores_repeated_pairs(self):
        stack_source = '''class GgStack < Formula
  test do
    system "gg", "--version"
  end
end
'''
        mcp_source = '''class GgMcp < Formula
  test do
    system "gg-mcp"
  end
end
'''
        stack_generated = '''class GgStack < Formula
  def install
    bin.install "gg"
  end
end
'''
        mcp_generated = '''class GgMcp < Formula
  def install
    bin.install "gg-mcp"
  end
end
'''

        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            stack_saved = directory / "gg-stack-saved.rb"
            stack_target = directory / "gg-stack.rb"
            mcp_saved = directory / "gg-mcp-saved.rb"
            mcp_target = directory / "gg-mcp.rb"
            stack_saved.write_text(stack_source, encoding="utf-8")
            stack_target.write_text(stack_generated, encoding="utf-8")
            mcp_saved.write_text(mcp_source, encoding="utf-8")
            mcp_target.write_text(mcp_generated, encoding="utf-8")

            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--pair",
                    str(stack_saved),
                    str(stack_target),
                    "--pair",
                    str(mcp_saved),
                    str(mcp_target),
                ],
                check=False,
                capture_output=True,
                text=True,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(
                'system "gg", "--version"',
                stack_target.read_text(encoding="utf-8"),
            )
            self.assertIn(
                'system "gg-mcp"', mcp_target.read_text(encoding="utf-8")
            )


# Verbatim excerpts of the cargo-dist 0.30.3 formulas from the v0.10.11 release
# (gg-stack.rb, gg-mcp.rb); only the URL/sha256 header is left out.
GENERATED_HELPERS = '''  def target_triple
    cpu = Hardware::CPU.arm? ? "aarch64" : "x86_64"
    os = OS.mac? ? "apple-darwin" : "unknown-linux-gnu"

    "#{cpu}-#{os}"
  end

  def install_binary_aliases!
    BINARY_ALIASES[target_triple.to_sym].each do |source, dests|
      dests.each do |dest|
        bin.install_symlink bin/source.to_s => dest
      end
    end
  end

'''
GENERATED_CALL = "    install_binary_aliases!\n"
# The install body of tap commit 053a31b2 (the accepted hand-repaired shape).
TAP_INSTALL = '''  def install
    if OS.mac? && Hardware::CPU.arm?
      bin.install "@BIN@"
    end
    if OS.mac? && Hardware::CPU.intel?
      bin.install "@BIN@"
    end
    if OS.linux? && Hardware::CPU.arm?
      bin.install "@BIN@"
    end
    if OS.linux? && Hardware::CPU.intel?
      bin.install "@BIN@"
    end

    cpu = Hardware::CPU.arm? ? "aarch64" : "x86_64"
    os = OS.mac? ? "apple-darwin" : "unknown-linux-gnu"
    BINARY_ALIASES[:"#{cpu}-#{os}"].each do |source, dests|
      dests.each do |dest|
        bin.install_symlink bin/source.to_s => dest
      end
    end

    # Homebrew will automatically install these, so we don't need to do that
    doc_files = Dir["README.*", "readme.*", "LICENSE", "LICENSE.*", "CHANGELOG.*"]
    leftover_contents = Dir["*"] - doc_files

    # Install any leftover files in pkgshare; these are probably config or
    # sample files.
    pkgshare.install(*leftover_contents) unless leftover_contents.empty?
  end
'''
INLINED = TAP_INSTALL.split("\n\n")[1] + "\n"
MAINTAINED_TEST = '''  test do
    assert_match version.to_s, shell_output("#{bin}/@BIN@ --version")
  end
'''
FORMULAS = (("GgStack", "gg", "gg-stack.rb"), ("GgMcp", "gg-mcp", "gg-mcp.rb"))


def formula(cls, binary, helpers=GENERATED_HELPERS, call=GENERATED_CALL, test=""):
    install = TAP_INSTALL.replace(INLINED, call)
    text = f'''class {cls} < Formula
  license "MIT"

  BINARY_ALIASES = {{
    "aarch64-apple-darwin": {{}},
    "aarch64-unknown-linux-gnu": {{}},
    "x86_64-apple-darwin": {{}},
    "x86_64-unknown-linux-gnu": {{}}
  }}

{helpers}{install}{test}end
'''
    return text.replace("@BIN@", binary)


class InlineHomebrewHelpersTest(unittest.TestCase):
    def write_formulas(self, directory, mcp_text=None):
        paths = []
        for cls, binary, name in FORMULAS:
            text = mcp_text if mcp_text and cls == "GgMcp" else formula(cls, binary)
            (directory / name).write_text(text, encoding="utf-8")
            paths.append(directory / name)
        return paths

    def test_inlines_generated_helpers_into_install(self):
        with tempfile.TemporaryDirectory() as directory:
            paths = self.write_formulas(Path(directory))
            load_helper().inline_helpers(paths)
            results = [path.read_text(encoding="utf-8") for path in paths]

        for (cls, binary, _), result in zip(FORMULAS, results):
            self.assertNotIn("target_triple", result)
            self.assertNotIn("install_binary_aliases!", result)
            self.assertIn(TAP_INSTALL.replace("@BIN@", binary), result)
            self.assertEqual(result, formula(cls, binary, helpers="", call=INLINED))

    def test_workflow_steps_restore_tests_and_inline_helpers(self):
        script = [sys.executable, str(SCRIPT)]
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            targets = self.write_formulas(directory)
            saved = [directory / f"saved-{name}" for _, _, name in FORMULAS]
            restore, inline = list(script), list(script)
            for (cls, binary, _), source, target in zip(FORMULAS, saved, targets):
                maintained = formula(cls, binary, "", INLINED, "\n" + MAINTAINED_TEST)
                source.write_text(maintained, encoding="utf-8")
                restore += ["--pair", str(source), str(target)]
                inline += ["--inline", str(target)]
            for command in (restore, inline):
                result = subprocess.run(command, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
            for source, target in zip(saved, targets):
                self.assertEqual(
                    target.read_text(encoding="utf-8"),
                    source.read_text(encoding="utf-8"),
                )

    def test_already_inlined_formulas_pass_through_unchanged(self):
        with tempfile.TemporaryDirectory() as directory:
            inlined = formula("GgMcp", "gg-mcp", helpers="", call=INLINED)
            paths = self.write_formulas(Path(directory), mcp_text=inlined)
            helper = load_helper()
            helper.inline_helpers(paths)
            stack = paths[0].read_text(encoding="utf-8")
            with mock.patch.object(helper.os, "replace") as replace:
                helper.inline_helpers(paths)
            replace.assert_not_called()
            self.assertEqual(paths[0].read_text(encoding="utf-8"), stack)
            self.assertEqual(paths[1].read_text(encoding="utf-8"), inlined)

    def test_unexpected_helper_shapes_fail_before_any_write(self):
        cases = {
            "modified helper body": dict(
                helpers=GENERATED_HELPERS.replace("bin/source.to_s", "source")
            ),
            "two calls": dict(call=GENERATED_CALL * 2),
            "helper without call": dict(call=""),
            "call without helpers": dict(helpers=""),
            "two definitions": dict(helpers=GENERATED_HELPERS * 2),
            "stray helper mention": dict(call=GENERATED_CALL + "    # target_triple\n"),
            "conditional call": dict(call="    install_binary_aliases! if true\n"),
        }
        for label, overrides in cases.items():
            with self.subTest(label), tempfile.TemporaryDirectory() as directory:
                malformed = formula("GgMcp", "gg-mcp", **overrides)
                paths = self.write_formulas(Path(directory), mcp_text=malformed)
                helper = load_helper()
                with self.assertRaisesRegex(helper.FormulaError, "gg-mcp.rb"):
                    helper.inline_helpers(paths)
                self.assertEqual(
                    paths[0].read_text(encoding="utf-8"), formula("GgStack", "gg")
                )
                self.assertEqual(paths[1].read_text(encoding="utf-8"), malformed)


if __name__ == "__main__":
    unittest.main()
