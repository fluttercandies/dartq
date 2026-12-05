import 'model_6.dart';

/// Model 7.
class Model7 {
  Model7(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model7 copyWith({int? value}) => Model7(value ?? this.value);

  @override
  String toString() => 'Model7($value)';
}

int helper7(int a, int b) {
  final m = Model7(a);
  return m.compute(b) + helper6(a, b);
}

String describe7(Model7 m) {
  if (m.value > 7) {
    return 'big ${m.value}';
  }
  return 'small';
}
