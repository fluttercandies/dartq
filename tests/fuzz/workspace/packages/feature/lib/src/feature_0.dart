import 'package:core/core.dart';

/// Feature 0, built on [Model0].
class Feature0 {
  Feature0(this.model);

  final Model0 model;

  int run(int input) {
    final base = helper0(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe0(model);
}

Feature0 makeFeature0(int v) => Feature0(Model0(v));
