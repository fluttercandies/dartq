/// Model 0.
class Model0 {
  Model0(this.value);

  final int value;

  int compute(int x) {
    final doubled = x * 2;
    return value + doubled;
  }

  Model0 copyWith({int? value}) => Model0(value ?? this.value);

  @override
  String toString() => 'Model0($value)';
}

int helper0(int a, int b) {
  final m = Model0(a);
  return m.compute(b) + 0;
}

String describe0(Model0 m) {
  if (m.value > 0) {
    return 'big ${m.value}';
  }
  return 'small';
}
