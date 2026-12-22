// The plugin of the IDE plugin-offload live tests: one lint with a
// correction, one warning, two fixes (a plain edit and a linked edit
// group), one assist. Ignore fixes come with the plugin server.
import 'package:analysis_server_plugin/edit/dart/correction_producer.dart';
import 'package:analysis_server_plugin/plugin.dart';
import 'package:analysis_server_plugin/registry.dart';
import 'package:analyzer/analysis_rule/analysis_rule.dart';
import 'package:analyzer/analysis_rule/rule_context.dart';
import 'package:analyzer/analysis_rule/rule_visitor_registry.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/ast/visitor.dart';
import 'package:analyzer/diagnostic/diagnostic.dart';
import 'package:analyzer/error/error.dart';
import 'package:analyzer_plugin/protocol/protocol_common.dart'
    show LinkedEditSuggestionKind;
import 'package:analyzer_plugin/utilities/assist/assist.dart';
import 'package:analyzer_plugin/utilities/change_builder/change_builder_core.dart';
import 'package:analyzer_plugin/utilities/fixes/fixes.dart';
import 'package:analyzer_plugin/utilities/range_factory.dart';

final plugin = OffloadPlugin();

class OffloadPlugin extends Plugin {
  @override
  String get name => 'offload_lints';

  @override
  void register(PluginRegistry registry) {
    registry.registerLintRule(NoBools());
    registry.registerWarningRule(NoTens());
    registry.registerFixForRule(NoBools.code, QuoteIt.new);
    registry.registerFixForRule(NoBools.code, Invert.new);
    registry.registerFixForRule(NoTens.code, QuoteIt.new);
    registry.registerAssist(InvertAssist.new);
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
