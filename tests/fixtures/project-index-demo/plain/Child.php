<?php
namespace Demo\Plain;

use Demo\Base;
use Demo\Contract;
use Demo\Mixin;

class Child extends Base implements Contract
{
    use Mixin;

    public function run(): void
    {
    }
}
