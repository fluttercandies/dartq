import 'model_1.dart';

/// Model 2.
class Model2 {
  Model2(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model2 copyWith({int? value}) => Model2(value ?? this.value);

  @override
  String toString() => 'Model2($value)';
}

int helper2(int a, int b) {
  final m = Model2(a);
  return m.compute(b) + helper1(a, b);
}

String describe2(Model2 m) {
  if (m.value > 2) {
    return 'big ${m.value}';
  }
  return 'small';
}
