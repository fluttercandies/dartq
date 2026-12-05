import 'model_0.dart';

/// Model 1.
class Model1 {
  Model1(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model1 copyWith({int? value}) => Model1(value ?? this.value);

  @override
  String toString() => 'Model1($value)';
}

int helper1(int a, int b) {
  final m = Model1(a);
  return m.compute(b) + helper0(a, b);
}

String describe1(Model1 m) {
  if (m.value > 1) {
    return 'big ${m.value}';
  }
  return 'small';
}
