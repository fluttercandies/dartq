import 'model_5.dart';

/// Model 6.
class Model6 {
  Model6(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model6 copyWith({int? value}) => Model6(value ?? this.value);

  @override
  String toString() => 'Model6($value)';
}

int helper6(int a, int b) {
  final m = Model6(a);
  return m.compute(b) + helper5(a, b);
}

String describe6(Model6 m) {
  if (m.value > 6) {
    return 'big ${m.value}';
  }
  return 'small';
}
