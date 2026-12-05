import 'package:analysis_server_plugin/plugin.dart';
import 'package:analysis_server_plugin/registry.dart';
import 'package:analyzer/analysis_rule/analysis_rule.dart';
import 'package:analyzer/analysis_rule/rule_context.dart';
import 'package:analyzer/analysis_rule/rule_visitor_registry.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/ast/visitor.dart';
import 'package:analyzer/dart/element/type.dart';
import 'package:analyzer/error/error.dart';
import 'dart:io';

final plugin = _Probe();

class _Probe extends Plugin {
  @override
  String get name => 'probe_lints';

  @override
  void register(PluginRegistry registry) {
    registry.registerWarningRule(NoFoo());
    registry.registerWarningRule(FooHasBar());
    registry.registerWarningRule(Listed());
  }
}

// Looks into another library's class only while the rule runs.
class FooHasBar extends AnalysisRule {
  FooHasBar() : super(name: 'foo_has_bar', description: code.problemMessage);

  static const LintCode code = LintCode('foo_has_bar', 'A foo whose type has bar.');

  @override
  LintCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addVariableDeclaration(this, _BarVisitor(this));
  }
}

class _BarVisitor extends SimpleAstVisitor<void> {
  _BarVisitor(this.rule);
  final FooHasBar rule;

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    var type = node.declaredFragment?.element.type;
    if (node.name.lexeme.startsWith('foo') &&
        type is InterfaceType &&
        type.element.getMethod('bar') != null) {
      rule.reportAtToken(node.name);
    }
  }
}

// Reads listed.txt beside the package's pubspec once per process.
class Listed extends AnalysisRule {
  Listed() : super(name: 'listed', description: code.problemMessage);

  static const LintCode code = LintCode('listed', 'This name is listed.');
  static final _names = <String, Set<String>>{};

  @override
  LintCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    var root = context.package?.root.path;
    if (root == null) return;
    var path = '$root/listed.txt';
    var names = _names.putIfAbsent(path, () => _read(path));
    registry.addVariableDeclaration(this, _ListedVisitor(this, names));
  }

  static Set<String> _read(String path) {
    var file = File(path);
    if (!file.existsSync()) return {};
    return file.readAsLinesSync().map((line) => line.trim()).toSet();
  }
}

class _ListedVisitor extends SimpleAstVisitor<void> {
  _ListedVisitor(this.rule, this.names);
  final Listed rule;
  final Set<String> names;

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    if (names.contains(node.name.lexeme)) {
      rule.reportAtToken(node.name);
    }
  }
}

class NoFoo extends AnalysisRule {
  NoFoo() : super(name: 'no_foo', description: code.problemMessage);

  static const LintCode code = LintCode('no_foo', 'Do not name a variable foo.');

  @override
  LintCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addVariableDeclaration(this, _Visitor(this));
  }
}

class _Visitor extends SimpleAstVisitor<void> {
  _Visitor(this.rule);
  final NoFoo rule;

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    if (node.name.lexeme.startsWith('foo')) {
      rule.reportAtToken(node.name);
    }
  }
}
