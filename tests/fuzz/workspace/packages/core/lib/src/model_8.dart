import 'model_7.dart';

/// Model 8.
class Model8 {
  Model8(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model8 copyWith({int? value}) => Model8(value ?? this.value);

  @override
  String toString() => 'Model8($value)';
}

int helper8(int a, int b) {
  final m = Model8(a);
  return m.compute(b) + helper7(a, b);
}

String describe8(Model8 m) {
  if (m.value > 8) {
    return 'big ${m.value}';
  }
  return 'small';
}
