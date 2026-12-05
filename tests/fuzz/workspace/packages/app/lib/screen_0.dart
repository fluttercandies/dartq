import 'package:core/core.dart';
import 'package:feature/feature.dart';
import 'package:meta/meta.dart';

@immutable
class Screen0 {
  const Screen0(this.title);

  final String title;

  int render(Feature0 feature) {
    final value = feature.run(0);
    if (value < 0) {
      return -value;
    }
    return value + Model0(value).compute(1);
  }
}

String title0() => makeFeature0(0).label();
