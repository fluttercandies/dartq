import 'model_4.dart';

/// Model 5.
class Model5 {
  Model5(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model5 copyWith({int? value}) => Model5(value ?? this.value);

  @override
  String toString() => 'Model5($value)';
}

int helper5(int a, int b) {
  final m = Model5(a);
  return m.compute(b) + helper4(a, b);
}

String describe5(Model5 m) {
  if (m.value > 5) {
    return 'big ${m.value}';
  }
  return 'small';
}
