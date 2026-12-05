import 'model_3.dart';

/// Model 4.
class Model4 {
  Model4(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model4 copyWith({int? value}) => Model4(value ?? this.value);

  @override
  String toString() => 'Model4($value)';
}

int helper4(int a, int b) {
  final m = Model4(a);
  return m.compute(b) + helper3(a, b);
}

String describe4(Model4 m) {
  if (m.value > 4) {
    return 'big ${m.value}';
  }
  return 'small';
}
