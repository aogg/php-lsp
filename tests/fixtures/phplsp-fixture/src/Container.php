<?php

namespace App;

/**
 * 容器类
 *
 * @mixin \App\TraitFeature MixAlias
 */
class Container
{
    public function get(string $id): object
    {
        return new $id();
    }
}
