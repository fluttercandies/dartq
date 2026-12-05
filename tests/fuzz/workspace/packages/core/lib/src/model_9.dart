import 'model_8.dart';

/// Model 9.
class Model9 {
  Model9(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model9 copyWith({int? value}) => Model9(value ?? this.value);

  @override
  String toString() => 'Model9($value)';
}

int helper9(int a, int b) {
  final m = Model9(a);
  return m.compute(b) + helper8(a, b);
}

String describe9(Model9 m) {
  if (m.value > 9) {
    return 'big ${m.value}';
  }
  return 'small';
}
