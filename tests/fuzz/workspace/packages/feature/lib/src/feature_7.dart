import 'package:core/core.dart';

/// Feature 7, built on [Model7].
class Feature7 {
  Feature7(this.model);

  final Model7 model;

  int run(int input) {
    final base = helper7(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe7(model);
}

Feature7 makeFeature7(int v) => Feature7(Model7(v));
