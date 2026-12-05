import 'model_2.dart';

/// Model 3.
class Model3 {
  Model3(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model3 copyWith({int? value}) => Model3(value ?? this.value);

  @override
  String toString() => 'Model3($value)';
}

int helper3(int a, int b) {
  final m = Model3(a);
  return m.compute(b) + helper2(a, b);
}

String describe3(Model3 m) {
  if (m.value > 3) {
    return 'big ${m.value}';
  }
  return 'small';
}
