import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen3 {
  const Screen3(this.title);

  final String title;

  int render(Feature3 feature) {
    final value = feature.run(3);
    if (value < 0) {
      return -value;
    }
    return value + Model3(value).compute(1);
  }
}

String title3() => makeFeature3(3).label();
