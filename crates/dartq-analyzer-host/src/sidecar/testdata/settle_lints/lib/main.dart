// The plugin of the analysis_server_plugin 0.3.26 / 0.3.27 sidecar and
// offload tests (settle_lints, settle_lints_0327: one source, two
// pubspecs): the offload fixture's rules, fixes and assist (one lint with
// a correction, one warning, two fixes, one assist), plus a warning that
// reads another library's elements — an import whose library declares a
// top-level function `banned` — so a dependency's API change moves a
// result the importing library's own diagnostics do not, and a warning
// whose rule reads a file through dart:io — an external input — only in
// a library that asks for it.
import 'dart:io';

import 'package:analysis_server_plugin/edit/dart/correction_producer.dart';
import 'package:analysis_server_plugin/plugin.dart';
import 'package:analysis_server_plugin/registry.dart';
import 'package:analyzer/analysis_rule/analysis_rule.dart';
import 'package:analyzer/analysis_rule/rule_context.dart';
import 'package:analyzer/analysis_rule/rule_visitor_registry.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/ast/visitor.dart';
import 'package:analyzer/error/error.dart';
import 'package:analyzer_plugin/protocol/protocol_common.dart'
    show LinkedEditSuggestionKind;
import 'package:analyzer_plugin/utilities/assist/assist.dart';
import 'package:analyzer_plugin/utilities/change_builder/change_builder_core.dart';
import 'package:analyzer_plugin/utilities/fixes/fixes.dart';
import 'package:analyzer_plugin/utilities/range_factory.dart';

final plugin = SettlePlugin();

class SettlePlugin extends Plugin {
  @override
  String get name => 'settle_lints';

  @override
  void register(PluginRegistry registry) {
    registry.registerLintRule(NoBools());
    registry.registerWarningRule(NoTens());
    registry.registerFixForRule(NoBools.code, QuoteIt.new);
    registry.registerFixForRule(NoBools.code, Invert.new);
    registry.registerFixForRule(NoTens.code, QuoteIt.new);
    registry.registerAssist(InvertAssist.new);
    registry.registerWarningRule(NoBannedImports());
    registry.registerWarningRule(NoListedNames());
  }
}

class NoBools extends AnalysisRule {
  static const LintCode code = LintCode(
    'no_bools',
    'Avoid boolean literals.',
    correctionMessage: 'Use a named constant.',
    uniqueName: 'LintCode.no_bools',
  );

  NoBools() : super(name: 'no_bools', description: 'No boolean literals.');

  @override
  DiagnosticCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addBooleanLiteral(this, _Bools(this));
  }
}

class _Bools extends SimpleAstVisitor<void> {
  final AnalysisRule rule;

  _Bools(this.rule);

  @override
  void visitBooleanLiteral(BooleanLiteral node) => rule.reportAtNode(node);
}

class NoTens extends AnalysisRule {
  static const LintCode code = LintCode(
    'no_tens',
    'Avoid the literal 10.',
    uniqueName: 'LintCode.no_tens',
    severity: DiagnosticSeverity.WARNING,
  );

  NoTens() : super(name: 'no_tens', description: 'No tens.');

  @override
  DiagnosticCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addIntegerLiteral(this, _Tens(this));
  }
}

class _Tens extends SimpleAstVisitor<void> {
  final AnalysisRule rule;

  _Tens(this.rule);

  @override
  void visitIntegerLiteral(IntegerLiteral node) {
    if (node.value == 10) rule.reportAtNode(node);
  }
}

class QuoteIt extends ResolvedCorrectionProducer {
  static const _kind = FixKind('offload.fix.quote', 50, 'Quote it');

  QuoteIt({required super.context});

  @override
  CorrectionApplicability get applicability => CorrectionApplicability.singleLocation;

  @override
  FixKind get fixKind => _kind;

  @override
  Future<void> compute(ChangeBuilder builder) async {
    var literal = node;
    await builder.addDartFileEdit(file, (builder) {
      builder.addSimpleInsertion(literal.offset, "'");
      builder.addSimpleInsertion(literal.end, "'");
    });
  }
}

class Invert extends ResolvedCorrectionProducer {
  static const _kind = FixKind('offload.fix.invert', 60, 'Invert it');

  Invert({required super.context});

  @override
  CorrectionApplicability get applicability => CorrectionApplicability.singleLocation;

  @override
  FixKind get fixKind => _kind;

  @override
  Future<void> compute(ChangeBuilder builder) async {
    if (node case BooleanLiteral(:var value)) {
      await builder.addDartFileEdit(file, (builder) {
        builder.addReplacement(range.node(node), (builder) {
          builder.addSimpleLinkedEdit('VALUE', '${!value}', kind: LinkedEditSuggestionKind.TYPE, suggestions: ['true', 'false']);
        });
      });
    }
  }
}

class InvertAssist extends ResolvedCorrectionProducer {
  static const _kind = AssistKind('offload.assist.invert', 30, 'Invert the boolean');

  InvertAssist({required super.context});

  @override
  CorrectionApplicability get applicability => CorrectionApplicability.singleLocation;

  @override
  AssistKind get assistKind => _kind;

  @override
  Future<void> compute(ChangeBuilder builder) async {
    if (node case BooleanLiteral(:var value)) {
      await builder.addDartFileEdit(file, (builder) {
        builder.addSimpleReplacement(range.node(node), '${!value}');
      });
    }
  }
}

class NoBannedImports extends AnalysisRule {
  static const LintCode code = LintCode(
    'no_banned_imports',
    'The imported library declares `banned`.',
    uniqueName: 'LintCode.no_banned_imports',
    severity: DiagnosticSeverity.WARNING,
  );

  NoBannedImports()
    : super(name: 'no_banned_imports', description: 'No banned imports.');

  @override
  DiagnosticCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addImportDirective(this, _Imports(this));
  }
}

class _Imports extends SimpleAstVisitor<void> {
  final AnalysisRule rule;

  _Imports(this.rule);

  @override
  void visitImportDirective(ImportDirective node) {
    var library = node.libraryImport?.importedLibrary;
    if (library?.getTopLevelFunction('banned') != null) rule.reportAtNode(node);
  }
}

class NoListedNames extends AnalysisRule {
  static const LintCode code = LintCode(
    'no_listed_names',
    'The name is listed in settle_listed.txt.',
    uniqueName: 'LintCode.no_listed_names',
    severity: DiagnosticSeverity.WARNING,
  );

  NoListedNames()
    : super(name: 'no_listed_names', description: 'No listed names.');

  @override
  DiagnosticCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    // Only a library that asks reads the list: the other fixtures' hosts
    // record no input.
    if (!context.definingUnit.content.contains('// settle: listed names')) return;
    var root = context.package?.root.path;
    if (root == null) return;
    var file = File('$root/settle_listed.txt');
    var names = file.existsSync()
        ? file.readAsLinesSync().map((line) => line.trim()).toSet()
        : const <String>{};
    registry.addVariableDeclaration(this, _Listed(this, names));
  }
}

class _Listed extends SimpleAstVisitor<void> {
  final AnalysisRule rule;
  final Set<String> names;

  _Listed(this.rule, this.names);

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    if (names.contains(node.name.lexeme)) rule.reportAtNode(node);
  }
}
